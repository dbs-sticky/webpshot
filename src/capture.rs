use crate::util::to_wide;
use crate::webp_enc::{ImageData, Pixels};
use std::cell::RefCell;
use std::ffi::c_void;
use windows_sys::core::BOOL;
use windows_sys::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows_sys::Win32::Graphics::Dwm::{
    DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute,
};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BeginPaint, BitBlt, CAPTUREBLT, CLEARTYPE_QUALITY,
    CLIP_DEFAULT_PRECIS, CreateCompatibleBitmap, CreateCompatibleDC, CreateDIBSection, CreateFontW,
    CreatePen, CreateSolidBrush, DIB_RGB_COLORS, DEFAULT_CHARSET, DEFAULT_PITCH, DeleteDC,
    DeleteObject, EndPaint, FF_SWISS, FillRect, GetDC, GetMonitorInfoW, GetTextExtentPoint32W,
    HBITMAP, HDC, HFONT, HGDIOBJ, InvalidateRect, MONITOR_DEFAULTTONEAREST, MONITORINFO,
    MonitorFromPoint, OUT_DEFAULT_PRECIS, PAINTSTRUCT, PS_SOLID, ReleaseDC, RoundRect, SRCCOPY,
    SelectObject, SetBkMode, SetTextColor, TRANSPARENT, TextOutW,
};
use windows_sys::Win32::System::Threading::GetCurrentProcessId;
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, SetCapture, SetFocus, VK_ESCAPE, VK_RETURN, VK_SPACE,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CS_DBLCLKS, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, EnumWindows,
    GWL_EXSTYLE, GWLP_USERDATA, GetClassNameW, GetCursorPos, GetMessageW, GetSystemMetrics,
    GetWindowLongW, GetWindowRect, GetWindowTextLengthW, GetWindowThreadProcessId, IDC_CROSS,
    IsIconic, IsWindowVisible, LoadCursorW, MSG, RegisterClassW, SM_CXVIRTUALSCREEN,
    SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SW_SHOW, SetCursor,
    SetForegroundWindow, SetWindowLongPtrW, ShowWindow, TranslateMessage, WM_CAPTURECHANGED,
    WM_DESTROY, WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_PAINT,
    WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETCURSOR, WNDCLASSW, WS_EX_LAYERED, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP, WS_VISIBLE,
};

const OVERLAY_CLASS: &str = "WebPShotOverlayClass";
const DRAG_THRESHOLD: i32 = 5;
const MIN_CAPTURE_PX: i32 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LocalRect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

impl LocalRect {
    fn width(self) -> i32 {
        (self.right - self.left).max(0)
    }

    fn height(self) -> i32 {
        (self.bottom - self.top).max(0)
    }

    fn contains(self, x: i32, y: i32) -> bool {
        x >= self.left && x < self.right && y >= self.top && y < self.bottom
    }

    fn from_points(x0: i32, y0: i32, x1: i32, y1: i32) -> Self {
        Self {
            left: x0.min(x1),
            top: y0.min(y1),
            right: x0.max(x1),
            bottom: y0.max(y1),
        }
    }
}

struct CapturedScreen {
    vx: i32,
    vy: i32,
    width: i32,
    height: i32,
    hdc_bright: HDC,
    bmp_bright: HBITMAP,
    old_bright: HGDIOBJ,
    bright_bits: *const u8,
    hdc_dim: HDC,
    bmp_dim: HBITMAP,
    old_dim: HGDIOBJ,
    hdc_back: HDC,
    bmp_back: HBITMAP,
    old_back: HGDIOBJ,
}

impl CapturedScreen {
    fn grab_all_monitors() -> Result<Self, String> {
        unsafe {
            let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let width = GetSystemMetrics(SM_CXVIRTUALSCREEN);
            let height = GetSystemMetrics(SM_CYVIRTUALSCREEN);
            if width <= 0 || height <= 0 {
                return Err("Virtual screen has zero dimensions".to_string());
            }

            let hdc_screen = GetDC(std::ptr::null_mut());
            if hdc_screen.is_null() {
                return Err("GetDC(screen) failed".to_string());
            }

            let (hdc_bright, bmp_bright, old_bright, bright_ptr) =
                match create_topdown_dib(hdc_screen, width, height) {
                    Ok(v) => v,
                    Err(e) => {
                        ReleaseDC(std::ptr::null_mut(), hdc_screen);
                        return Err(e);
                    }
                };

            let blt_ok = BitBlt(
                hdc_bright,
                0,
                0,
                width,
                height,
                hdc_screen,
                vx,
                vy,
                SRCCOPY | CAPTUREBLT,
            );
            if blt_ok == 0 {
                SelectObject(hdc_bright, old_bright);
                DeleteObject(bmp_bright as HGDIOBJ);
                DeleteDC(hdc_bright);
                ReleaseDC(std::ptr::null_mut(), hdc_screen);
                return Err("BitBlt screen capture failed".to_string());
            }

            let (hdc_dim, bmp_dim, old_dim, dim_ptr) =
                match create_topdown_dib(hdc_screen, width, height) {
                    Ok(v) => v,
                    Err(e) => {
                        SelectObject(hdc_bright, old_bright);
                        DeleteObject(bmp_bright as HGDIOBJ);
                        DeleteDC(hdc_bright);
                        ReleaseDC(std::ptr::null_mut(), hdc_screen);
                        return Err(e);
                    }
                };

            // Pre-compute smoothly darkened 46% screen copy (zero stipple, ~2ms in release)
            let total_bytes = (width as usize) * (height as usize) * 4;
            let src = std::slice::from_raw_parts(bright_ptr as *const u8, total_bytes);
            let dst = std::slice::from_raw_parts_mut(dim_ptr as *mut u8, total_bytes);
            for (d, &s) in dst.iter_mut().zip(src.iter()) {
                *d = ((s as u32 * 118) >> 8) as u8;
            }

            let hdc_back = CreateCompatibleDC(hdc_screen);
            let bmp_back = CreateCompatibleBitmap(hdc_screen, width, height);
            let old_back = if !hdc_back.is_null() && !bmp_back.is_null() {
                SelectObject(hdc_back, bmp_back as HGDIOBJ)
            } else {
                std::ptr::null_mut()
            };

            ReleaseDC(std::ptr::null_mut(), hdc_screen);

            if hdc_back.is_null() || bmp_back.is_null() {
                if !bmp_back.is_null() {
                    DeleteObject(bmp_back as HGDIOBJ);
                }
                if !hdc_back.is_null() {
                    DeleteDC(hdc_back);
                }
                SelectObject(hdc_dim, old_dim);
                DeleteObject(bmp_dim as HGDIOBJ);
                DeleteDC(hdc_dim);
                SelectObject(hdc_bright, old_bright);
                DeleteObject(bmp_bright as HGDIOBJ);
                DeleteDC(hdc_bright);
                return Err("Failed to create overlay backbuffer".to_string());
            }

            Ok(Self {
                vx,
                vy,
                width,
                height,
                hdc_bright,
                bmp_bright,
                old_bright,
                bright_bits: bright_ptr as *const u8,
                hdc_dim,
                bmp_dim,
                old_dim,
                hdc_back,
                bmp_back,
                old_back,
            })
        }
    }

    fn crop_to_rgb(&self, rect: LocalRect) -> Option<ImageData> {
        let x0 = rect.left.clamp(0, self.width);
        let y0 = rect.top.clamp(0, self.height);
        let x1 = rect.right.clamp(0, self.width);
        let y1 = rect.bottom.clamp(0, self.height);
        let cw = x1 - x0;
        let ch = y1 - y0;
        if cw < MIN_CAPTURE_PX || ch < MIN_CAPTURE_PX {
            return None;
        }

        let stride_px = self.width as usize;
        let total_bytes = stride_px * (self.height as usize) * 4;
        let src = unsafe { std::slice::from_raw_parts(self.bright_bits, total_bytes) };

        let mut rgb = Vec::with_capacity((cw as usize) * (ch as usize) * 3);
        for y in y0 as usize..y1 as usize {
            let row_start = (y * stride_px + x0 as usize) * 4;
            let row_end = (y * stride_px + x1 as usize) * 4;
            for px in src[row_start..row_end].chunks_exact(4) {
                rgb.push(px[2]); // R
                rgb.push(px[1]); // G
                rgb.push(px[0]); // B
            }
        }

        Some(ImageData {
            width: cw as u32,
            height: ch as u32,
            pixels: Pixels::Rgb(rgb),
        })
    }
}

impl Drop for CapturedScreen {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.hdc_back, self.old_back);
            DeleteObject(self.bmp_back as HGDIOBJ);
            DeleteDC(self.hdc_back);

            SelectObject(self.hdc_dim, self.old_dim);
            DeleteObject(self.bmp_dim as HGDIOBJ);
            DeleteDC(self.hdc_dim);

            SelectObject(self.hdc_bright, self.old_bright);
            DeleteObject(self.bmp_bright as HGDIOBJ);
            DeleteDC(self.hdc_bright);
        }
    }
}

unsafe fn create_topdown_dib(
    hdc_ref: HDC,
    width: i32,
    height: i32,
) -> Result<(HDC, HBITMAP, HGDIOBJ, *mut c_void), String> {
    unsafe {
        let hdc = CreateCompatibleDC(hdc_ref);
        if hdc.is_null() {
            return Err("CreateCompatibleDC failed".to_string());
        }
        let mut bi: BITMAPINFO = std::mem::zeroed();
        bi.bmiHeader = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height, // top-down scanlines
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..std::mem::zeroed()
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        let bmp = CreateDIBSection(hdc, &bi, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0);
        if bmp.is_null() || bits.is_null() {
            DeleteDC(hdc);
            return Err("CreateDIBSection failed".to_string());
        }
        let old = SelectObject(hdc, bmp as HGDIOBJ);
        Ok((hdc, bmp, old, bits))
    }
}

struct EnumCtx {
    vx: i32,
    vy: i32,
    vw: i32,
    vh: i32,
    self_pid: u32,
    targets: Vec<LocalRect>,
}

fn enumerate_visible_windows(vx: i32, vy: i32, vw: i32, vh: i32) -> Vec<LocalRect> {
    let mut ctx = EnumCtx {
        vx,
        vy,
        vw,
        vh,
        self_pid: unsafe { GetCurrentProcessId() },
        targets: Vec::with_capacity(64),
    };
    unsafe {
        EnumWindows(Some(enum_windows_proc), (&mut ctx as *mut EnumCtx) as LPARAM);
    }
    ctx.targets
}

unsafe extern "system" fn enum_windows_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    unsafe {
        let ctx = &mut *(lparam as *mut EnumCtx);

        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == ctx.self_pid {
            return 1;
        }
        if IsWindowVisible(hwnd) == 0 || IsIconic(hwnd) != 0 {
            return 1;
        }

        // Skip cloaked Windows 11 UWP / other-virtual-desktop windows
        let mut cloaked: u32 = 0;
        let hr = DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED as u32,
            (&mut cloaked as *mut u32).cast(),
            std::mem::size_of::<u32>() as u32,
        );
        if hr == 0 && cloaked != 0 {
            return 1;
        }

        let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        if (ex_style & WS_EX_TRANSPARENT) != 0 && (ex_style & WS_EX_LAYERED) != 0 {
            return 1;
        }

        let mut class_buf = [0u16; 128];
        let class_len = GetClassNameW(hwnd, class_buf.as_mut_ptr(), class_buf.len() as i32);
        if class_len > 0 {
            let cls = String::from_utf16_lossy(&class_buf[..class_len as usize]);
            if matches!(
                cls.as_str(),
                "Progman"
                    | "WorkerW"
                    | "DV2ControlHost"
                    | "Windows.UI.Input.InputSite.WindowClass"
                    | "EdgeUiInputTopWndClass"
                    | "EdgeUiInputWndClass"
            ) {
                return 1;
            }
        }

        // Skip untitled invisible-chrome tool windows (common Electron/Chrome helpers)
        if (ex_style & WS_EX_TOOLWINDOW) != 0 && GetWindowTextLengthW(hwnd) == 0 {
            return 1;
        }

        // Prefer DWM extended frame bounds so Windows 11 invisible shadow borders are excluded
        let mut r: RECT = std::mem::zeroed();
        let hr_bounds = DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS as u32,
            (&mut r as *mut RECT).cast(),
            std::mem::size_of::<RECT>() as u32,
        );
        if hr_bounds != 0 && GetWindowRect(hwnd, &mut r) == 0 {
            return 1;
        }

        let left = (r.left - ctx.vx).clamp(0, ctx.vw);
        let top = (r.top - ctx.vy).clamp(0, ctx.vh);
        let right = (r.right - ctx.vx).clamp(0, ctx.vw);
        let bottom = (r.bottom - ctx.vy).clamp(0, ctx.vh);

        if right - left >= 20 && bottom - top >= 20 {
            ctx.targets.push(LocalRect {
                left,
                top,
                right,
                bottom,
            });
        }
        1
    }
}

struct OverlayState {
    screen: CapturedScreen,
    windows: Vec<LocalRect>,
    hovered: Option<LocalRect>,
    anchor: Option<(i32, i32)>,
    dragging: bool,
    drag_rect: Option<LocalRect>,
    result_rect: Option<LocalRect>,
    done: bool,
    badge_font: HFONT,
}

impl OverlayState {
    fn hit_test_window(&self, x: i32, y: i32) -> Option<LocalRect> {
        self.windows.iter().copied().find(|r| r.contains(x, y))
    }

    fn clamp_pt(&self, x: i32, y: i32) -> (i32, i32) {
        (x.clamp(0, self.screen.width), y.clamp(0, self.screen.height))
    }

    fn active_rect(&self) -> Option<(LocalRect, bool)> {
        if self.dragging {
            self.drag_rect.map(|r| (r, false))
        } else {
            self.hovered.map(|r| (r, true))
        }
    }

    fn paint(&self, hwnd: HWND) {
        unsafe {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc_win = BeginPaint(hwnd, &mut ps);
            if hdc_win.is_null() {
                return;
            }

            let w = self.screen.width;
            let h = self.screen.height;
            let back = self.screen.hdc_back;

            if let Some((r, is_window_hover)) = self.active_rect() {
                // Four dimmed bands surrounding the crisp bright selection (zero overdraw)
                if r.top > 0 {
                    BitBlt(back, 0, 0, w, r.top, self.screen.hdc_dim, 0, 0, SRCCOPY);
                }
                if r.bottom < h {
                    BitBlt(
                        back,
                        0,
                        r.bottom,
                        w,
                        h - r.bottom,
                        self.screen.hdc_dim,
                        0,
                        r.bottom,
                        SRCCOPY,
                    );
                }
                if r.left > 0 && r.height() > 0 {
                    BitBlt(
                        back,
                        0,
                        r.top,
                        r.left,
                        r.height(),
                        self.screen.hdc_dim,
                        0,
                        r.top,
                        SRCCOPY,
                    );
                }
                if r.right < w && r.height() > 0 {
                    BitBlt(
                        back,
                        r.right,
                        r.top,
                        w - r.right,
                        r.height(),
                        self.screen.hdc_dim,
                        r.right,
                        r.top,
                        SRCCOPY,
                    );
                }
                if r.width() > 0 && r.height() > 0 {
                    BitBlt(
                        back,
                        r.left,
                        r.top,
                        r.width(),
                        r.height(),
                        self.screen.hdc_bright,
                        r.left,
                        r.top,
                        SRCCOPY,
                    );
                }

                // Accent border: sky-cyan when snapping a window, Windows blue when dragging a region
                let accent = if is_window_hover {
                    rgb(56, 189, 248)
                } else {
                    rgb(46, 160, 255)
                };
                draw_selection_border(back, r, accent, w, h);

                // Dimension + hint pill badge
                let label = if is_window_hover {
                    format!(
                        "{} \u{00D7} {}  \u{00B7}  Click to snap, drag to crop, F for monitor",
                        r.width(),
                        r.height()
                    )
                } else {
                    format!("{} \u{00D7} {}", r.width(), r.height())
                };
                draw_badge(back, self.badge_font, r, &label, w, h);
            } else {
                BitBlt(back, 0, 0, w, h, self.screen.hdc_dim, 0, 0, SRCCOPY);
                let mut pt = POINT { x: 0, y: 0 };
                GetCursorPos(&mut pt);
                let mon = monitor_rect_at_screen_pt(
                    pt,
                    self.screen.vx,
                    self.screen.vy,
                    w,
                    h,
                );
                draw_centered_hint(
                    back,
                    self.badge_font,
                    mon,
                    "Drag to crop  \u{00B7}  F for full monitor  \u{00B7}  Esc to cancel",
                );
            }

            let px = ps.rcPaint.left;
            let py = ps.rcPaint.top;
            let pw = ps.rcPaint.right - ps.rcPaint.left;
            let ph = ps.rcPaint.bottom - ps.rcPaint.top;
            BitBlt(hdc_win, px, py, pw, ph, back, px, py, SRCCOPY);

            EndPaint(hwnd, &ps);
        }
    }
}

impl Drop for OverlayState {
    fn drop(&mut self) {
        unsafe {
            if !self.badge_font.is_null() {
                DeleteObject(self.badge_font as HGDIOBJ);
            }
        }
    }
}

/// Freeze all monitors, show smooth alpha-dimmed overlay with window-hover snapping and region drag,
/// and return the cropped RGB `ImageData` (or `None` if cancelled).
pub fn select_region(hinstance: HINSTANCE) -> Result<Option<ImageData>, String> {
    // 1. Snapshot visible windows BEFORE creating the overlay
    let vx = unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) };
    let vy = unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) };
    let vw = unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) };
    let vh = unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN) };

    let windows = enumerate_visible_windows(vx, vy, vw, vh);
    let screen = CapturedScreen::grab_all_monitors()?;

    register_overlay_class(hinstance);

    let mut initial_pt = POINT { x: 0, y: 0 };
    unsafe {
        GetCursorPos(&mut initial_pt);
    }
    let lx = (initial_pt.x - screen.vx).clamp(0, screen.width);
    let ly = (initial_pt.y - screen.vy).clamp(0, screen.height);

    let initial_hovered = windows.iter().copied().find(|r| r.contains(lx, ly));
    let (ov_x, ov_y, ov_w, ov_h) = (screen.vx, screen.vy, screen.width, screen.height);

    let state = Box::new(RefCell::new(OverlayState {
        screen,
        windows,
        hovered: initial_hovered,
        anchor: None,
        dragging: false,
        drag_rect: None,
        result_rect: None,
        done: false,
        badge_font: std::ptr::null_mut(),
    }));

    let class_name = to_wide(OVERLAY_CLASS);
    let title = to_wide("WebPShot Capture");

    let state_ptr = &*state as *const RefCell<OverlayState>;
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            class_name.as_ptr(),
            title.as_ptr(),
            WS_POPUP | WS_VISIBLE,
            ov_x,
            ov_y,
            ov_w,
            ov_h,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinstance,
            std::ptr::null(),
        )
    };
    if hwnd.is_null() {
        return Err("Failed to create capture overlay window".to_string());
    }

    unsafe {
        let dpi = GetDpiForWindow(hwnd).max(96) as i32;
        state.borrow_mut().badge_font = create_badge_font(dpi);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);
        ShowWindow(hwnd, SW_SHOW);
        SetForegroundWindow(hwnd);
        SetFocus(hwnd);
        InvalidateRect(hwnd, std::ptr::null(), 0);
    }

    // Modal overlay message loop until user confirms or cancels
    let mut msg: MSG = unsafe { std::mem::zeroed() };
    while !state.borrow().done {
        let r = unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) };
        if r <= 0 {
            break;
        }
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    // Ensure overlay is already destroyed before cropping so the screen unfreezes immediately
    let final_state = state.borrow();
    let cropped = final_state
        .result_rect
        .and_then(|r| final_state.screen.crop_to_rgb(r));
    Ok(cropped)
}

fn register_overlay_class(hinstance: HINSTANCE) {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let class_name = to_wide(OVERLAY_CLASS);
        unsafe {
            let wc = WNDCLASSW {
                style: CS_DBLCLKS,
                lpfnWndProc: Some(overlay_wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinstance,
                hIcon: std::ptr::null_mut(),
                hCursor: LoadCursorW(std::ptr::null_mut(), IDC_CROSS),
                hbrBackground: std::ptr::null_mut(),
                lpszMenuName: std::ptr::null(),
                lpszClassName: class_name.as_ptr(),
            };
            RegisterClassW(&wc);
        }
    });
}

unsafe extern "system" fn overlay_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        let ptr = windows_sys::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW(
            hwnd,
            GWLP_USERDATA,
        ) as *const RefCell<OverlayState>;
        if ptr.is_null() {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }
        let cell = &*ptr;

        match msg {
            WM_ERASEBKGND => 1,
            WM_SETCURSOR => {
                SetCursor(LoadCursorW(std::ptr::null_mut(), IDC_CROSS));
                1
            }
            WM_PAINT => {
                cell.borrow().paint(hwnd);
                0
            }
            WM_MOUSEMOVE => {
                let needs_repaint = {
                    let mut state = cell.borrow_mut();
                    let (x, y) = state.clamp_pt(get_x_lparam(lparam), get_y_lparam(lparam));
                    if let Some((ax, ay)) = state.anchor {
                        if !state.dragging
                            && ((x - ax).abs() >= DRAG_THRESHOLD
                                || (y - ay).abs() >= DRAG_THRESHOLD)
                        {
                            state.dragging = true;
                        }
                        if state.dragging {
                            let new_rect = LocalRect::from_points(ax, ay, x, y);
                            if state.drag_rect != Some(new_rect) {
                                state.drag_rect = Some(new_rect);
                                true
                            } else {
                                false
                            }
                        } else {
                            false
                        }
                    } else {
                        let hit = state.hit_test_window(x, y);
                        if state.hovered != hit {
                            state.hovered = hit;
                            true
                        } else {
                            false
                        }
                    }
                };
                if needs_repaint {
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                0
            }
            WM_LBUTTONDOWN => {
                {
                    let mut state = cell.borrow_mut();
                    let (x, y) = state.clamp_pt(get_x_lparam(lparam), get_y_lparam(lparam));
                    state.anchor = Some((x, y));
                    state.dragging = false;
                    state.drag_rect = None;
                    state.hovered = state.hit_test_window(x, y);
                }
                SetCapture(hwnd);
                0
            }
            WM_LBUTTONUP => {
                {
                    let mut state = cell.borrow_mut();
                    let (x, y) = state.clamp_pt(get_x_lparam(lparam), get_y_lparam(lparam));
                    if state.dragging {
                        if let Some((ax, ay)) = state.anchor {
                            let r = LocalRect::from_points(ax, ay, x, y);
                            if r.width() >= MIN_CAPTURE_PX && r.height() >= MIN_CAPTURE_PX {
                                state.result_rect = Some(r);
                            }
                        }
                    } else if let Some(win_rect) = state.hovered {
                        state.result_rect = Some(win_rect);
                    }
                    state.anchor = None;
                    state.dragging = false;
                }
                // Borrow dropped before ReleaseCapture (sends WM_CAPTURECHANGED) and DestroyWindow (sends WM_DESTROY)
                ReleaseCapture();
                DestroyWindow(hwnd);
                0
            }
            WM_RBUTTONDOWN | WM_RBUTTONUP => {
                ReleaseCapture();
                cell.borrow_mut().result_rect = None;
                DestroyWindow(hwnd);
                0
            }
            WM_KEYDOWN => {
                let vk = wparam as u16;
                if vk == VK_ESCAPE {
                    ReleaseCapture();
                    cell.borrow_mut().result_rect = None;
                    DestroyWindow(hwnd);
                } else if vk == b'F' as u16 {
                    let mut pt = POINT { x: 0, y: 0 };
                    GetCursorPos(&mut pt);
                    {
                        let mut state = cell.borrow_mut();
                        let mon = monitor_rect_at_screen_pt(
                            pt,
                            state.screen.vx,
                            state.screen.vy,
                            state.screen.width,
                            state.screen.height,
                        );
                        state.result_rect = Some(mon);
                        state.anchor = None;
                        state.dragging = false;
                    }
                    ReleaseCapture();
                    DestroyWindow(hwnd);
                } else if vk == VK_RETURN || vk == VK_SPACE {
                    let should_close = {
                        let mut state = cell.borrow_mut();
                        if !state.dragging {
                            if let Some(win_rect) = state.hovered {
                                state.result_rect = Some(win_rect);
                                true
                            } else {
                                false
                            }
                        } else {
                            false
                        }
                    };
                    if should_close {
                        DestroyWindow(hwnd);
                    }
                }
                0
            }
            WM_CAPTURECHANGED => {
                let mut state = cell.borrow_mut();
                if state.anchor.is_some() && !state.done {
                    state.anchor = None;
                    state.dragging = false;
                }
                0
            }
            WM_DESTROY => {
                cell.borrow_mut().done = true;
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

fn get_x_lparam(lp: LPARAM) -> i32 {
    (lp as i16) as i32
}

fn get_y_lparam(lp: LPARAM) -> i32 {
    ((lp >> 16) as i16) as i32
}

const fn rgb(r: u8, g: u8, b: u8) -> u32 {
    (r as u32) | ((g as u32) << 8) | ((b as u32) << 16)
}

unsafe fn create_badge_font(dpi: i32) -> HFONT {
    let face = to_wide("Segoe UI");
    let height = -((13 * dpi + 48) / 96);
    unsafe {
        CreateFontW(
            height,
            0,
            0,
            0,
            600, // Semibold
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            OUT_DEFAULT_PRECIS as u32,
            CLIP_DEFAULT_PRECIS as u32,
            CLEARTYPE_QUALITY as u32,
            (DEFAULT_PITCH | FF_SWISS) as u32,
            face.as_ptr(),
        )
    }
}

unsafe fn draw_selection_border(hdc: HDC, r: LocalRect, accent: u32, vw: i32, vh: i32) {
    unsafe {
        // Draw 2px crisp border just outside (clamped inside virtual screen so maximized edges stay visible)
        let bx0 = (r.left - 2).max(0);
        let by0 = (r.top - 2).max(0);
        let bx1 = (r.right + 2).min(vw);
        let by1 = (r.bottom + 2).min(vh);

        let brush = CreateSolidBrush(accent);
        let top = RECT {
            left: bx0,
            top: by0,
            right: bx1,
            bottom: (by0 + 2).min(vh),
        };
        let bot = RECT {
            left: bx0,
            top: (by1 - 2).max(0),
            right: bx1,
            bottom: by1,
        };
        let left = RECT {
            left: bx0,
            top: by0,
            right: (bx0 + 2).min(vw),
            bottom: by1,
        };
        let right = RECT {
            left: (bx1 - 2).max(0),
            top: by0,
            right: bx1,
            bottom: by1,
        };
        FillRect(hdc, &top, brush);
        FillRect(hdc, &bot, brush);
        FillRect(hdc, &left, brush);
        FillRect(hdc, &right, brush);
        DeleteObject(brush as HGDIOBJ);
    }
}

unsafe fn draw_badge(hdc: HDC, font: HFONT, r: LocalRect, text: &str, vw: i32, vh: i32) {
    unsafe {
        let old_font = if !font.is_null() {
            SelectObject(hdc, font as HGDIOBJ)
        } else {
            std::ptr::null_mut()
        };

        let wide: Vec<u16> = text.encode_utf16().collect();
        let mut sz = SIZE { cx: 0, cy: 0 };
        GetTextExtentPoint32W(hdc, wide.as_ptr(), wide.len() as i32, &mut sz);

        let pad_x = 10;
        let pad_y = 5;
        let badge_w = sz.cx + pad_x * 2;
        let badge_h = sz.cy + pad_y * 2;

        let bx = r.left.clamp(8, (vw - badge_w - 8).max(8));
        let by = if r.top >= badge_h + 10 {
            r.top - badge_h - 6
        } else if r.bottom + badge_h + 10 <= vh {
            r.bottom + 6
        } else {
            // Maximized or full-height window: tuck neatly inside the top-left corner
            (r.top + 12).clamp(8, (vh - badge_h - 8).max(8))
        };

        let bg_brush = CreateSolidBrush(rgb(20, 24, 31));
        let border_pen = CreatePen(PS_SOLID, 1, rgb(70, 82, 98));
        let old_brush = SelectObject(hdc, bg_brush as HGDIOBJ);
        let old_pen = SelectObject(hdc, border_pen as HGDIOBJ);

        RoundRect(hdc, bx, by, bx + badge_w, by + badge_h, 10, 10);

        SetBkMode(hdc, TRANSPARENT as i32);
        SetTextColor(hdc, rgb(244, 247, 252));
        TextOutW(hdc, bx + pad_x, by + pad_y, wide.as_ptr(), wide.len() as i32);

        SelectObject(hdc, old_pen);
        SelectObject(hdc, old_brush);
        DeleteObject(border_pen as HGDIOBJ);
        DeleteObject(bg_brush as HGDIOBJ);
        if !old_font.is_null() {
            SelectObject(hdc, old_font);
        }
    }
}

/// Resolve the physical-pixel `LocalRect` of the monitor containing screen-space `pt`.
fn monitor_rect_at_screen_pt(pt: POINT, vx: i32, vy: i32, vw: i32, vh: i32) -> LocalRect {
    unsafe {
        let hmon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        if !hmon.is_null() {
            let mut mi: MONITORINFO = std::mem::zeroed();
            mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
            if GetMonitorInfoW(hmon, &mut mi) != 0 {
                let left = (mi.rcMonitor.left - vx).clamp(0, vw);
                let top = (mi.rcMonitor.top - vy).clamp(0, vh);
                let right = (mi.rcMonitor.right - vx).clamp(0, vw);
                let bottom = (mi.rcMonitor.bottom - vy).clamp(0, vh);
                if right - left >= MIN_CAPTURE_PX && bottom - top >= MIN_CAPTURE_PX {
                    return LocalRect {
                        left,
                        top,
                        right,
                        bottom,
                    };
                }
            }
        }
    }
    LocalRect {
        left: 0,
        top: 0,
        right: vw,
        bottom: vh,
    }
}

unsafe fn draw_centered_hint(hdc: HDC, font: HFONT, mon: LocalRect, text: &str) {
    unsafe {
        let old_font = if !font.is_null() {
            SelectObject(hdc, font as HGDIOBJ)
        } else {
            std::ptr::null_mut()
        };

        let wide: Vec<u16> = text.encode_utf16().collect();
        let mut sz = SIZE { cx: 0, cy: 0 };
        GetTextExtentPoint32W(hdc, wide.as_ptr(), wide.len() as i32, &mut sz);

        let pad_x = 12;
        let pad_y = 6;
        let badge_w = sz.cx + pad_x * 2;
        let badge_h = sz.cy + pad_y * 2;

        let bx = mon.left + ((mon.width() - badge_w) / 2).max(8);
        let by = mon.top + 18;

        let bg_brush = CreateSolidBrush(rgb(20, 24, 31));
        let border_pen = CreatePen(PS_SOLID, 1, rgb(70, 82, 98));
        let old_brush = SelectObject(hdc, bg_brush as HGDIOBJ);
        let old_pen = SelectObject(hdc, border_pen as HGDIOBJ);

        RoundRect(hdc, bx, by, bx + badge_w, by + badge_h, 10, 10);

        SetBkMode(hdc, TRANSPARENT as i32);
        SetTextColor(hdc, rgb(244, 247, 252));
        TextOutW(hdc, bx + pad_x, by + pad_y, wide.as_ptr(), wide.len() as i32);

        SelectObject(hdc, old_pen);
        SelectObject(hdc, old_brush);
        DeleteObject(border_pen as HGDIOBJ);
        DeleteObject(bg_brush as HGDIOBJ);
        if !old_font.is_null() {
            SelectObject(hdc, old_font);
        }
    }
}
