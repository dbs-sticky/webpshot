use crate::clipboard;
use crate::util::to_wide;
use crate::webp_enc::{ImageData, Pixels, validate_image_dimensions};
use std::cell::RefCell;
use std::ffi::c_void;
use windows_sys::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows_sys::Win32::Graphics::Dwm::{
    DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute,
};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BeginPaint, BitBlt, CAPTUREBLT, CLEARTYPE_QUALITY,
    CLIP_DEFAULT_PRECIS, CombineRgn, CreateCompatibleBitmap, CreateCompatibleDC, CreateDIBSection,
    CreateFontW, CreatePen, CreateRectRgn, CreateSolidBrush, DEFAULT_CHARSET, DEFAULT_PITCH,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, EndPaint, FF_SWISS, FillRect, GdiFlush, GetDC,
    GetMonitorInfoW, GetTextExtentPoint32W, HBITMAP, HDC, HFONT, HGDIOBJ, HRGN, InvalidateRect,
    MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint, OUT_DEFAULT_PRECIS, PAINTSTRUCT,
    PS_SOLID, RGN_OR, ReleaseDC, RoundRect, SRCCOPY, SelectClipRgn, SelectObject, SetBkMode,
    SetTextColor, TRANSPARENT, TextOutW,
};
use windows_sys::Win32::System::Threading::GetCurrentProcessId;
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, SetCapture, SetFocus, VK_ESCAPE, VK_RETURN, VK_SPACE,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CS_DBLCLKS, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, EnumWindows,
    GWL_EXSTYLE, GWLP_USERDATA, GetClassNameW, GetCursorPos, GetMessageW, GetSystemMetrics,
    GetWindowLongPtrW, GetWindowLongW, GetWindowRect, GetWindowTextLengthW,
    GetWindowThreadProcessId, IDC_CROSS, IsIconic, IsWindow, IsWindowVisible, LoadCursorW, MSG,
    PostQuitMessage, RegisterClassW, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN, SW_SHOW, SetCursor, SetForegroundWindow, SetWindowLongPtrW, ShowWindow,
    TranslateMessage, WM_CAPTURECHANGED, WM_DESTROY, WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MOUSEMOVE, WM_PAINT, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETCURSOR, WNDCLASSW,
    WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP, WS_VISIBLE,
};
use windows_sys::core::BOOL;

const OVERLAY_CLASS: &str = "WebPShotOverlayClass";
const DRAG_THRESHOLD: i32 = 5;
const MIN_CAPTURE_PX: i32 = 4;
const HINT_TEXT: &str = "Drag to crop  \u{00B7}  F for full monitor  \u{00B7}  Esc to cancel";

pub struct CaptureSelection {
    pub image: ImageData,
    /// Clipboard sequence sampled at selection confirmation before dispatching async encoding.
    pub clipboard_seq: u32,
}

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

    fn is_empty(self) -> bool {
        self.right <= self.left || self.bottom <= self.top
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

    fn clamp_to_bounds(self, w: i32, h: i32) -> Self {
        Self {
            left: self.left.clamp(0, w),
            top: self.top.clamp(0, h),
            right: self.right.clamp(0, w),
            bottom: self.bottom.clamp(0, h),
        }
    }

    fn expand(self, pad: i32, w: i32, h: i32) -> Self {
        Self {
            left: (self.left - pad).max(0),
            top: (self.top - pad).max(0),
            right: (self.right + pad).min(w),
            bottom: (self.bottom + pad).min(h),
        }
    }

    fn intersect(self, other: Self) -> Self {
        Self {
            left: self.left.max(other.left),
            top: self.top.max(other.top),
            right: self.right.min(other.right),
            bottom: self.bottom.min(other.bottom),
        }
    }

    fn to_win_rect(self) -> RECT {
        RECT {
            left: self.left,
            top: self.top,
            right: self.right,
            bottom: self.bottom,
        }
    }
}

/// RAII wrapper for `GetDC(NULL)` so every early return releases the screen DC cleanly.
struct ScreenDcGuard(HDC);

impl ScreenDcGuard {
    fn acquire() -> Result<Self, String> {
        // SAFETY: Passing null acquires the entire virtual screen DC.
        let hdc = unsafe { GetDC(std::ptr::null_mut()) };
        if hdc.is_null() {
            Err("GetDC(screen) failed".to_string())
        } else {
            Ok(Self(hdc))
        }
    }
}

impl Drop for ScreenDcGuard {
    fn drop(&mut self) {
        // SAFETY: `self.0` was acquired from `GetDC(NULL)`.
        unsafe {
            ReleaseDC(std::ptr::null_mut(), self.0);
        }
    }
}

/// RAII wrapper for a top-down 32-bit BGRA DIB section + memory DC.
struct DibSurface {
    hdc: HDC,
    bmp: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u8,
    byte_len: usize,
}

impl DibSurface {
    fn create(hdc_ref: HDC, width: i32, height: i32) -> Result<Self, String> {
        let byte_len = usize::try_from(width)
            .ok()
            .and_then(|w| usize::try_from(height).ok().and_then(|h| w.checked_mul(h)))
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| "Screen capture buffer size overflow".to_string())?;

        // SAFETY: Creating a compatible DC and 32-bit top-down DIB section; cleaned up on any failure.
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
            let bmp =
                CreateDIBSection(hdc, &bi, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0);
            if bmp.is_null() || bits.is_null() {
                if !bmp.is_null() {
                    DeleteObject(bmp as HGDIOBJ);
                }
                DeleteDC(hdc);
                return Err("CreateDIBSection failed".to_string());
            }
            let old = SelectObject(hdc, bmp as HGDIOBJ);
            if old.is_null() {
                DeleteObject(bmp as HGDIOBJ);
                DeleteDC(hdc);
                return Err("SelectObject(DIB) failed".to_string());
            }
            Ok(Self {
                hdc,
                bmp,
                old,
                bits: bits.cast::<u8>(),
                byte_len,
            })
        }
    }

    fn as_slice(&self) -> &[u8] {
        // SAFETY: `bits` points to `byte_len` valid bytes owned by `self.bmp` until Drop.
        unsafe { std::slice::from_raw_parts(self.bits, self.byte_len) }
    }

    fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: Exclusive `&mut self` guarantees unique access to `self.bmp`'s DIB memory.
        unsafe { std::slice::from_raw_parts_mut(self.bits, self.byte_len) }
    }
}

impl Drop for DibSurface {
    fn drop(&mut self) {
        // SAFETY: Restores previous bitmap before deleting owned bitmap and DC.
        unsafe {
            SelectObject(self.hdc, self.old);
            DeleteObject(self.bmp as HGDIOBJ);
            DeleteDC(self.hdc);
        }
    }
}

/// RAII wrapper for a compatible bitmap + memory DC used as the overlay backbuffer.
struct BackBuffer {
    hdc: HDC,
    bmp: HBITMAP,
    old: HGDIOBJ,
}

impl BackBuffer {
    fn create(hdc_ref: HDC, width: i32, height: i32) -> Result<Self, String> {
        // SAFETY: Creates compatible DC and bitmap; cleans up on any partial failure.
        unsafe {
            let hdc = CreateCompatibleDC(hdc_ref);
            if hdc.is_null() {
                return Err("CreateCompatibleDC(backbuffer) failed".to_string());
            }
            let bmp = CreateCompatibleBitmap(hdc_ref, width, height);
            if bmp.is_null() {
                DeleteDC(hdc);
                return Err("CreateCompatibleBitmap(backbuffer) failed".to_string());
            }
            let old = SelectObject(hdc, bmp as HGDIOBJ);
            if old.is_null() {
                DeleteObject(bmp as HGDIOBJ);
                DeleteDC(hdc);
                return Err("SelectObject(backbuffer) failed".to_string());
            }
            Ok(Self { hdc, bmp, old })
        }
    }
}

impl Drop for BackBuffer {
    fn drop(&mut self) {
        // SAFETY: Restores prior object before deleting owned bitmap and DC.
        unsafe {
            SelectObject(self.hdc, self.old);
            DeleteObject(self.bmp as HGDIOBJ);
            DeleteDC(self.hdc);
        }
    }
}

struct CapturedScreen {
    vx: i32,
    vy: i32,
    width: i32,
    height: i32,
    bright: DibSurface,
    dim: DibSurface,
    back: BackBuffer,
}

impl CapturedScreen {
    fn grab_all_monitors() -> Result<Self, String> {
        let (vx, vy, width, height) = unsafe {
            (
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN),
                GetSystemMetrics(SM_CYVIRTUALSCREEN),
            )
        };
        if width <= 0 || height <= 0 {
            return Err("Virtual screen has zero dimensions".to_string());
        }

        let screen_dc = ScreenDcGuard::acquire()?;
        let bright = DibSurface::create(screen_dc.0, width, height)?;

        // SAFETY: `bright.hdc` and `screen_dc.0` are live DCs covering `(vx, vy, width, height)`.
        let blt_ok = unsafe {
            BitBlt(
                bright.hdc,
                0,
                0,
                width,
                height,
                screen_dc.0,
                vx,
                vy,
                SRCCOPY | CAPTUREBLT,
            )
        };
        if blt_ok == 0 {
            return Err("BitBlt screen capture failed".to_string());
        }

        // R7: Synchronize GDI batch queue before direct CPU access to the DIB section memory.
        unsafe {
            GdiFlush();
        }

        let mut dim = DibSurface::create(screen_dc.0, width, height)?;
        for (d, &s) in dim.as_mut_slice().iter_mut().zip(bright.as_slice().iter()) {
            *d = ((s as u32 * 118) >> 8) as u8;
        }

        let back = BackBuffer::create(screen_dc.0, width, height)?;
        drop(screen_dc);

        Ok(Self {
            vx,
            vy,
            width,
            height,
            bright,
            dim,
            back,
        })
    }

    fn crop_to_rgb(&self, rect: LocalRect) -> Result<Option<ImageData>, String> {
        let x0 = rect.left.clamp(0, self.width);
        let y0 = rect.top.clamp(0, self.height);
        let x1 = rect.right.clamp(0, self.width);
        let y1 = rect.bottom.clamp(0, self.height);
        let cw = x1 - x0;
        let ch = y1 - y0;
        if cw < MIN_CAPTURE_PX || ch < MIN_CAPTURE_PX {
            return Ok(None);
        }

        // R5: Validate output crop dimensions and decoded byte budget before allocating.
        let rgb_bytes = validate_image_dimensions(cw as u32, ch as u32, 3)?;

        let stride_px = self.width as usize;
        let src = self.bright.as_slice();
        let mut rgb = Vec::with_capacity(rgb_bytes);

        for y in y0 as usize..y1 as usize {
            let row_start = (y * stride_px + x0 as usize) * 4;
            let row_end = (y * stride_px + x1 as usize) * 4;
            let (pixels, _) = src[row_start..row_end].as_chunks::<4>();
            for &[b, g, r, _] in pixels {
                rgb.extend_from_slice(&[r, g, b]);
            }
        }

        Ok(Some(ImageData {
            width: cw as u32,
            height: ch as u32,
            pixels: Pixels::Rgb(rgb),
        }))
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
    // SAFETY: `ctx` outlives the synchronous `EnumWindows` callback invocation.
    unsafe {
        EnumWindows(
            Some(enum_windows_proc),
            (&mut ctx as *mut EnumCtx) as LPARAM,
        );
    }
    ctx.targets
}

unsafe extern "system" fn enum_windows_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: `lparam` points to the stack-owned `EnumCtx` in `enumerate_visible_windows`.
    unsafe {
        let ctx = &mut *(lparam as *mut EnumCtx);

        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == ctx.self_pid || IsWindowVisible(hwnd) == 0 || IsIconic(hwnd) != 0 {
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

/// Compute minimal dirty rectangles covering every pixel that changed between two drag rectangles
/// (including old/new 2px borders and old/new badges). Guaranteed to cover the exact symmetric
/// difference even when crossing the anchor in any direction.
fn compute_drag_dirty_rects(
    old_rect: LocalRect,
    new_rect: LocalRect,
    old_badge: Option<LocalRect>,
    new_badge: Option<LocalRect>,
    vw: i32,
    vh: i32,
) -> Vec<LocalRect> {
    let mut rects = Vec::with_capacity(6);
    let pad = 3; // covers 2px outer border + 1px safety margin

    // Horizontal edge deltas (left and right edges moving)
    let y_min = old_rect.top.min(new_rect.top);
    let y_max = old_rect.bottom.max(new_rect.bottom);

    if old_rect.left != new_rect.left {
        let r =
            LocalRect::from_points(old_rect.left, y_min, new_rect.left, y_max).expand(pad, vw, vh);
        if !r.is_empty() {
            rects.push(r);
        }
    }
    if old_rect.right != new_rect.right {
        let r = LocalRect::from_points(old_rect.right, y_min, new_rect.right, y_max)
            .expand(pad, vw, vh);
        if !r.is_empty() {
            rects.push(r);
        }
    }

    // Vertical edge deltas (top and bottom edges moving)
    let x_min = old_rect.left.min(new_rect.left);
    let x_max = old_rect.right.max(new_rect.right);

    if old_rect.top != new_rect.top {
        let r =
            LocalRect::from_points(x_min, old_rect.top, x_max, new_rect.top).expand(pad, vw, vh);
        if !r.is_empty() {
            rects.push(r);
        }
    }
    if old_rect.bottom != new_rect.bottom {
        let r = LocalRect::from_points(x_min, old_rect.bottom, x_max, new_rect.bottom)
            .expand(pad, vw, vh);
        if !r.is_empty() {
            rects.push(r);
        }
    }

    if let Some(ob) = old_badge {
        let r = ob.expand(2, vw, vh);
        if !r.is_empty() {
            rects.push(r);
        }
    }
    if let Some(nb) = new_badge {
        let r = nb.expand(2, vw, vh);
        if !r.is_empty() {
            rects.push(r);
        }
    }

    rects
}

fn format_selection_label(r: LocalRect, is_window_hover: bool) -> String {
    if is_window_hover {
        format!(
            "{} \u{00D7} {}  \u{00B7}  Click to snap, drag to crop, F for monitor",
            r.width(),
            r.height()
        )
    } else {
        format!("{} \u{00D7} {}", r.width(), r.height())
    }
}

fn compute_badge_rect(r: LocalRect, badge_w: i32, badge_h: i32, vw: i32, vh: i32) -> LocalRect {
    let bx = r.left.clamp(8, (vw - badge_w - 8).max(8));
    let by = if r.top >= badge_h + 10 {
        r.top - badge_h - 6
    } else if r.bottom + badge_h + 10 <= vh {
        r.bottom + 6
    } else {
        // Maximized or full-height window: tuck neatly inside the top-left corner
        (r.top + 12).clamp(8, (vh - badge_h - 8).max(8))
    };
    LocalRect {
        left: bx,
        top: by,
        right: (bx + badge_w).min(vw),
        bottom: (by + badge_h).min(vh),
    }
}

fn compute_centered_hint_rect(mon: LocalRect, badge_w: i32, badge_h: i32) -> LocalRect {
    let bx = mon.left + ((mon.width() - badge_w) / 2).max(8);
    let by = mon.top + 18;
    LocalRect {
        left: bx,
        top: by,
        right: (bx + badge_w).min(mon.right),
        bottom: (by + badge_h).min(mon.bottom),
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
    confirm_clip_seq: Option<u32>,
    done: bool,
    badge_font: HFONT,
    // R8: Dirty-rect tracking so backbuffer composition updates only changed areas
    last_visual_rect: Option<(LocalRect, bool)>,
    last_badge_rect: Option<LocalRect>,
    last_hint_mon: Option<LocalRect>,
    pending_dirty: Vec<LocalRect>,
    needs_full_repaint: bool,
}

impl OverlayState {
    fn hit_test_window(&self, x: i32, y: i32) -> Option<LocalRect> {
        self.windows.iter().copied().find(|r| r.contains(x, y))
    }

    fn clamp_pt(&self, x: i32, y: i32) -> (i32, i32) {
        (
            x.clamp(0, self.screen.width),
            y.clamp(0, self.screen.height),
        )
    }

    fn active_rect(&self) -> Option<(LocalRect, bool)> {
        if self.dragging {
            self.drag_rect.map(|r| (r, false))
        } else {
            self.hovered.map(|r| (r, true))
        }
    }

    fn measure_badge(&self, text: &str, pad_x: i32, pad_y: i32) -> (i32, i32) {
        unsafe {
            let hdc = self.screen.back.hdc;
            let old_font = if !self.badge_font.is_null() {
                SelectObject(hdc, self.badge_font as HGDIOBJ)
            } else {
                std::ptr::null_mut()
            };
            let wide: Vec<u16> = text.encode_utf16().collect();
            let mut sz = SIZE { cx: 0, cy: 0 };
            GetTextExtentPoint32W(hdc, wide.as_ptr(), wide.len() as i32, &mut sz);
            if !old_font.is_null() {
                SelectObject(hdc, old_font);
            }
            (sz.cx + pad_x * 2, sz.cy + pad_y * 2)
        }
    }

    fn current_badge_rect(&self, cur_mon: LocalRect) -> Option<LocalRect> {
        let (w, h) = (self.screen.width, self.screen.height);
        if let Some((r, is_window_hover)) = self.active_rect() {
            let label = format_selection_label(r, is_window_hover);
            let (bw, bh) = self.measure_badge(&label, 10, 5);
            Some(compute_badge_rect(r, bw, bh, w, h))
        } else {
            let (bw, bh) = self.measure_badge(HINT_TEXT, 12, 6);
            Some(compute_centered_hint_rect(cur_mon, bw, bh))
        }
    }

    /// Record dirty rectangles for a state change and return the Win32 RECTs to invalidate.
    fn queue_transition_dirty(&mut self, cur_mon: LocalRect) -> Vec<LocalRect> {
        let (w, h) = (self.screen.width, self.screen.height);
        let new_visual = self.active_rect();
        let new_badge = self.current_badge_rect(cur_mon);

        let rects = match (self.last_visual_rect, new_visual) {
            // Fast path: dragging selection resize/move -> only thin edge delta strips + badges
            (Some((old_r, false)), Some((new_r, false))) => {
                compute_drag_dirty_rects(old_r, new_r, self.last_badge_rect, new_badge, w, h)
            }
            // Mode transitions (hover->drag, window A->window B, empty<->window)
            (old_v, new_v) => {
                let mut out = Vec::with_capacity(4);
                if let Some((r, _)) = old_v {
                    out.push(r.expand(3, w, h));
                }
                if let Some((r, _)) = new_v {
                    out.push(r.expand(3, w, h));
                }
                if let Some(ob) = self.last_badge_rect {
                    out.push(ob.expand(2, w, h));
                }
                if let Some(nb) = new_badge {
                    out.push(nb.expand(2, w, h));
                }
                out
            }
        };

        self.last_visual_rect = new_visual;
        self.last_badge_rect = new_badge;
        self.last_hint_mon = if new_visual.is_none() {
            Some(cur_mon)
        } else {
            None
        };

        self.pending_dirty.extend_from_slice(&rects);
        rects
    }

    fn paint(&mut self, hwnd: HWND) {
        // SAFETY: Runs on the overlay's owning UI thread during `WM_PAINT`.
        unsafe {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc_win = BeginPaint(hwnd, &mut ps);
            if hdc_win.is_null() {
                return;
            }

            let w = self.screen.width;
            let h = self.screen.height;
            let full = LocalRect {
                left: 0,
                top: 0,
                right: w,
                bottom: h,
            };
            let paint_clip = LocalRect {
                left: ps.rcPaint.left,
                top: ps.rcPaint.top,
                right: ps.rcPaint.right,
                bottom: ps.rcPaint.bottom,
            }
            .clamp_to_bounds(w, h);

            let back = self.screen.back.hdc;
            let active = self.active_rect();

            let mut cur_pt = POINT { x: 0, y: 0 };
            GetCursorPos(&mut cur_pt);
            let cur_mon = monitor_rect_at_screen_pt(cur_pt, self.screen.vx, self.screen.vy, w, h);

            // Decide which regions to compose in the backbuffer
            let is_external_partial =
                !self.needs_full_repaint && self.pending_dirty.is_empty() && paint_clip != full;
            let hint_mon = if is_external_partial {
                self.last_hint_mon.unwrap_or(cur_mon)
            } else {
                cur_mon
            };

            let regions: Vec<LocalRect> =
                if self.needs_full_repaint || self.pending_dirty.is_empty() || paint_clip == full {
                    self.needs_full_repaint = false;
                    self.pending_dirty.clear();
                    if !is_external_partial {
                        self.last_visual_rect = active;
                        self.last_badge_rect = self.current_badge_rect(hint_mon);
                        self.last_hint_mon = if active.is_none() {
                            Some(hint_mon)
                        } else {
                            None
                        };
                    }
                    vec![paint_clip]
                } else {
                    let mut clipped = Vec::with_capacity(self.pending_dirty.len());
                    for dr in self.pending_dirty.drain(..) {
                        let inter = dr.intersect(paint_clip);
                        if !inter.is_empty() {
                            clipped.push(inter);
                        }
                    }
                    if clipped.is_empty() {
                        clipped.push(paint_clip);
                    }
                    clipped
                };

            // 1. Compose dimmed + bright background strictly inside each dirty region
            for &clip in &regions {
                compose_background_in_clip(
                    back,
                    self.screen.dim.hdc,
                    self.screen.bright.hdc,
                    active.map(|(r, _)| r),
                    w,
                    h,
                    clip,
                );
            }

            // 2. Draw border & badge/hint clipped strictly to the freshly restored dirty regions
            //    so partial/external WM_PAINT never overdraws ClearType text onto uncleaned pixels.
            let clip_rgn = build_clip_region(&regions);
            if !clip_rgn.is_null() {
                SelectClipRgn(back, clip_rgn);
            }
            if let Some((r, is_window_hover)) = active {
                let accent = if is_window_hover {
                    rgb(56, 189, 248)
                } else {
                    rgb(46, 160, 255)
                };
                draw_selection_border(back, r, accent, w, h);

                let label = format_selection_label(r, is_window_hover);
                draw_badge(back, self.badge_font, r, &label, w, h);
            } else {
                draw_centered_hint(back, self.badge_font, hint_mon, HINT_TEXT);
            }
            if !clip_rgn.is_null() {
                SelectClipRgn(back, std::ptr::null_mut());
                DeleteObject(clip_rgn as HGDIOBJ);
            }

            // 3. Copy only the composed dirty regions to the window DC
            for &clip in &regions {
                BitBlt(
                    hdc_win,
                    clip.left,
                    clip.top,
                    clip.width(),
                    clip.height(),
                    back,
                    clip.left,
                    clip.top,
                    SRCCOPY,
                );
            }

            EndPaint(hwnd, &ps);
        }
    }
}

impl Drop for OverlayState {
    fn drop(&mut self) {
        // SAFETY: `badge_font` was created with `CreateFontW` and owned by `OverlayState`.
        unsafe {
            if !self.badge_font.is_null() {
                DeleteObject(self.badge_font as HGDIOBJ);
            }
        }
    }
}

/// Freeze all monitors, show smooth dimmed overlay with window-hover snapping, region drag, and `F`
/// full-monitor capture, returning the cropped RGB `ImageData` plus clipboard sequence at confirm.
pub fn select_region(hinstance: HINSTANCE) -> Result<Option<CaptureSelection>, String> {
    let screen = CapturedScreen::grab_all_monitors()?;
    let windows = enumerate_visible_windows(screen.vx, screen.vy, screen.width, screen.height);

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
        confirm_clip_seq: None,
        done: false,
        badge_font: std::ptr::null_mut(),
        last_visual_rect: None,
        last_badge_rect: None,
        last_hint_mon: None,
        pending_dirty: Vec::new(),
        needs_full_repaint: true,
    }));

    let class_name = to_wide(OVERLAY_CLASS);
    let title = to_wide("WebPShot Capture");

    let state_ptr = &*state as *const RefCell<OverlayState>;
    // SAFETY: `state` outlives the overlay window (destroyed before this function returns).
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
    let mut quit_code: Option<i32> = None;
    while !state.borrow().done {
        let r = unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) };
        if r == 0 {
            quit_code = Some(msg.wParam as i32);
            break;
        }
        if r < 0 {
            break;
        }
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    // Guarantee overlay hwnd is torn down and GWLP_USERDATA is cleared BEFORE `state` drops,
    // even if the loop exited early via WM_QUIT or GetMessageW failure.
    if !state.borrow().done {
        {
            let mut st = state.borrow_mut();
            st.result_rect = None;
            st.confirm_clip_seq = None;
        }
        unsafe {
            if IsWindow(hwnd) != 0 {
                DestroyWindow(hwnd);
            }
            if IsWindow(hwnd) != 0 {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            }
        }
    }

    if let Some(code) = quit_code {
        // Re-post WM_QUIT so the outer application loop terminates cleanly.
        unsafe {
            PostQuitMessage(code);
        }
        return Ok(None);
    }

    // Overlay is already destroyed before cropping so the screen unfreezes immediately
    let final_state = state.borrow();
    let Some(rect) = final_state.result_rect else {
        return Ok(None);
    };
    let clipboard_seq = final_state
        .confirm_clip_seq
        .unwrap_or_else(clipboard::sequence_number);
    match final_state.screen.crop_to_rgb(rect)? {
        Some(image) => Ok(Some(CaptureSelection {
            image,
            clipboard_seq,
        })),
        None => Ok(None),
    }
}

fn register_overlay_class(hinstance: HINSTANCE) {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let class_name = to_wide(OVERLAY_CLASS);
        // SAFETY: Registers a static process-wide window class once.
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
    // SAFETY: `GWLP_USERDATA` points to `RefCell<OverlayState>` on `select_region`'s stack for
    // the full lifetime of `hwnd`. Borrows are always released before synchronous Win32 calls.
    unsafe {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<OverlayState>;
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
                cell.borrow_mut().paint(hwnd);
                0
            }
            WM_MOUSEMOVE => {
                let mut cur_pt = POINT { x: 0, y: 0 };
                GetCursorPos(&mut cur_pt);

                let dirty_rects = {
                    let mut state = cell.borrow_mut();
                    let (x, y) = state.clamp_pt(get_x_lparam(lparam), get_y_lparam(lparam));
                    let cur_mon = monitor_rect_at_screen_pt(
                        cur_pt,
                        state.screen.vx,
                        state.screen.vy,
                        state.screen.width,
                        state.screen.height,
                    );

                    let changed = if let Some((ax, ay)) = state.anchor {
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
                            hit.is_none() && state.last_hint_mon != Some(cur_mon)
                        }
                    };

                    if changed {
                        state.queue_transition_dirty(cur_mon)
                    } else {
                        Vec::new()
                    }
                };

                for dr in dirty_rects {
                    let r = dr.to_win_rect();
                    InvalidateRect(hwnd, &r, 0);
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
                let seq = clipboard::sequence_number();
                {
                    let mut state = cell.borrow_mut();
                    let (x, y) = state.clamp_pt(get_x_lparam(lparam), get_y_lparam(lparam));
                    if state.dragging {
                        if let Some((ax, ay)) = state.anchor {
                            let r = LocalRect::from_points(ax, ay, x, y);
                            if r.width() >= MIN_CAPTURE_PX && r.height() >= MIN_CAPTURE_PX {
                                state.result_rect = Some(r);
                                state.confirm_clip_seq = Some(seq);
                            }
                        }
                    } else if let Some(win_rect) = state.hovered {
                        state.result_rect = Some(win_rect);
                        state.confirm_clip_seq = Some(seq);
                    }
                    state.anchor = None;
                    state.dragging = false;
                }
                ReleaseCapture();
                DestroyWindow(hwnd);
                0
            }
            WM_RBUTTONDOWN | WM_RBUTTONUP => {
                ReleaseCapture();
                {
                    let mut state = cell.borrow_mut();
                    state.result_rect = None;
                    state.confirm_clip_seq = None;
                }
                DestroyWindow(hwnd);
                0
            }
            WM_KEYDOWN => {
                let vk = wparam as u16;
                if vk == VK_ESCAPE {
                    ReleaseCapture();
                    {
                        let mut state = cell.borrow_mut();
                        state.result_rect = None;
                        state.confirm_clip_seq = None;
                    }
                    DestroyWindow(hwnd);
                } else if vk == b'F' as u16 {
                    let mut pt = POINT { x: 0, y: 0 };
                    GetCursorPos(&mut pt);
                    let seq = clipboard::sequence_number();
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
                        state.confirm_clip_seq = Some(seq);
                        state.anchor = None;
                        state.dragging = false;
                    }
                    ReleaseCapture();
                    DestroyWindow(hwnd);
                } else if vk == VK_RETURN || vk == VK_SPACE {
                    let seq = clipboard::sequence_number();
                    let should_close = {
                        let mut state = cell.borrow_mut();
                        if !state.dragging
                            && let Some(win_rect) = state.hovered
                        {
                            state.result_rect = Some(win_rect);
                            state.confirm_clip_seq = Some(seq);
                            true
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
                let mut cur_pt = POINT { x: 0, y: 0 };
                GetCursorPos(&mut cur_pt);

                let dirty_rects = {
                    let mut state = cell.borrow_mut();
                    if state.anchor.is_some() && !state.done {
                        let was_dragging = state.dragging;
                        state.anchor = None;
                        state.dragging = false;
                        state.drag_rect = None;
                        if was_dragging {
                            let (lx, ly) = state
                                .clamp_pt(cur_pt.x - state.screen.vx, cur_pt.y - state.screen.vy);
                            state.hovered = state.hit_test_window(lx, ly);
                            let cur_mon = monitor_rect_at_screen_pt(
                                cur_pt,
                                state.screen.vx,
                                state.screen.vy,
                                state.screen.width,
                                state.screen.height,
                            );
                            state.queue_transition_dirty(cur_mon)
                        } else {
                            Vec::new()
                        }
                    } else {
                        Vec::new()
                    }
                };
                for dr in dirty_rects {
                    let r = dr.to_win_rect();
                    InvalidateRect(hwnd, &r, 0);
                }
                0
            }
            WM_DESTROY => {
                cell.borrow_mut().done = true;
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

unsafe fn build_clip_region(regions: &[LocalRect]) -> HRGN {
    let mut iter = regions.iter().filter(|r| !r.is_empty());
    let Some(&first) = iter.next() else {
        return std::ptr::null_mut();
    };
    // SAFETY: Creates GDI regions from valid clamped coordinates; temp regions are always deleted.
    unsafe {
        let union = CreateRectRgn(first.left, first.top, first.right, first.bottom);
        if union.is_null() {
            return std::ptr::null_mut();
        }
        for &r in iter {
            let part = CreateRectRgn(r.left, r.top, r.right, r.bottom);
            if !part.is_null() {
                CombineRgn(union, union, part, RGN_OR);
                DeleteObject(part as HGDIOBJ);
            }
        }
        union
    }
}

unsafe fn blit_clipped(dst: HDC, src: HDC, band: LocalRect, clip: LocalRect) {
    let r = band.intersect(clip);
    if !r.is_empty() {
        // SAFETY: `r` is clamped inside both `dst` and `src` bounds.
        unsafe {
            BitBlt(
                dst,
                r.left,
                r.top,
                r.width(),
                r.height(),
                src,
                r.left,
                r.top,
                SRCCOPY,
            );
        }
    }
}

unsafe fn compose_background_in_clip(
    back: HDC,
    dim: HDC,
    bright: HDC,
    selection: Option<LocalRect>,
    w: i32,
    h: i32,
    clip: LocalRect,
) {
    if clip.is_empty() {
        return;
    }
    unsafe {
        if let Some(r) = selection {
            blit_clipped(
                back,
                dim,
                LocalRect {
                    left: 0,
                    top: 0,
                    right: w,
                    bottom: r.top,
                },
                clip,
            );
            blit_clipped(
                back,
                dim,
                LocalRect {
                    left: 0,
                    top: r.bottom,
                    right: w,
                    bottom: h,
                },
                clip,
            );
            blit_clipped(
                back,
                dim,
                LocalRect {
                    left: 0,
                    top: r.top,
                    right: r.left,
                    bottom: r.bottom,
                },
                clip,
            );
            blit_clipped(
                back,
                dim,
                LocalRect {
                    left: r.right,
                    top: r.top,
                    right: w,
                    bottom: r.bottom,
                },
                clip,
            );
            blit_clipped(back, bright, r, clip);
        } else {
            blit_clipped(
                back,
                dim,
                LocalRect {
                    left: 0,
                    top: 0,
                    right: w,
                    bottom: h,
                },
                clip,
            );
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
    // SAFETY: Null-terminated font face string; returned HFONT is destroyed on OverlayState drop.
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
        let br = compute_badge_rect(r, badge_w, badge_h, vw, vh);

        let bg_brush = CreateSolidBrush(rgb(20, 24, 31));
        let border_pen = CreatePen(PS_SOLID, 1, rgb(70, 82, 98));
        let old_brush = SelectObject(hdc, bg_brush as HGDIOBJ);
        let old_pen = SelectObject(hdc, border_pen as HGDIOBJ);

        RoundRect(
            hdc,
            br.left,
            br.top,
            br.left + badge_w,
            br.top + badge_h,
            10,
            10,
        );

        SetBkMode(hdc, TRANSPARENT as i32);
        SetTextColor(hdc, rgb(244, 247, 252));
        TextOutW(
            hdc,
            br.left + pad_x,
            br.top + pad_y,
            wide.as_ptr(),
            wide.len() as i32,
        );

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
    // SAFETY: Standard Win32 monitor geometry query with properly sized MONITORINFO.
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
        let hr = compute_centered_hint_rect(mon, badge_w, badge_h);

        let bg_brush = CreateSolidBrush(rgb(20, 24, 31));
        let border_pen = CreatePen(PS_SOLID, 1, rgb(70, 82, 98));
        let old_brush = SelectObject(hdc, bg_brush as HGDIOBJ);
        let old_pen = SelectObject(hdc, border_pen as HGDIOBJ);

        RoundRect(
            hdc,
            hr.left,
            hr.top,
            hr.left + badge_w,
            hr.top + badge_h,
            10,
            10,
        );

        SetBkMode(hdc, TRANSPARENT as i32);
        SetTextColor(hdc, rgb(244, 247, 252));
        TextOutW(
            hdc,
            hr.left + pad_x,
            hr.top + pad_y,
            wide.as_ptr(),
            wide.len() as i32,
        );

        SelectObject(hdc, old_pen);
        SelectObject(hdc, old_brush);
        DeleteObject(border_pen as HGDIOBJ);
        DeleteObject(bg_brush as HGDIOBJ);
        if !old_font.is_null() {
            SelectObject(hdc, old_font);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Render a simplified 2D grid (0 = dim, 1 = bright, 2 = border, 3 = badge) inside `clip`.
    fn render_grid_in_clip(
        grid: &mut [u8],
        w: i32,
        h: i32,
        sel: LocalRect,
        badge: LocalRect,
        clip: LocalRect,
    ) {
        let clip = clip.clamp_to_bounds(w, h);
        let border = sel.expand(2, w, h);
        for y in clip.top..clip.bottom {
            for x in clip.left..clip.right {
                let v = if badge.contains(x, y) {
                    3
                } else if sel.contains(x, y) {
                    1
                } else if border.contains(x, y) {
                    2
                } else {
                    0
                };
                grid[(y * w + x) as usize] = v;
            }
        }
    }

    #[test]
    fn r8_dirty_rect_composition_matches_full_redraw_across_all_drag_directions() {
        let (w, h) = (320, 200);
        let full = LocalRect {
            left: 0,
            top: 0,
            right: w,
            bottom: h,
        };
        let anchor = (160, 100);

        // Drag through all 4 quadrants crossing the anchor in both axes, including screen edges
        let path = [
            (200, 130),
            (215, 135),
            (240, 150),
            (180, 110),
            (120, 70),  // crossed anchor to top-left
            (10, 5),    // near top-left edge (badge flips below)
            (315, 195), // crossed to bottom-right edge
            (5, 195),   // bottom-left
        ];

        let mut incremental = vec![0u8; (w * h) as usize];
        let mut prev_rect = LocalRect::from_points(anchor.0, anchor.1, path[0].0, path[0].1);
        let mut prev_badge = compute_badge_rect(prev_rect, 60, 20, w, h);
        render_grid_in_clip(&mut incremental, w, h, prev_rect, prev_badge, full);

        for &(x, y) in &path[1..] {
            let new_rect = LocalRect::from_points(anchor.0, anchor.1, x, y);
            let new_badge = compute_badge_rect(new_rect, 60, 20, w, h);
            let dirty = compute_drag_dirty_rects(
                prev_rect,
                new_rect,
                Some(prev_badge),
                Some(new_badge),
                w,
                h,
            );

            for dr in dirty {
                render_grid_in_clip(&mut incremental, w, h, new_rect, new_badge, dr);
            }

            let mut reference = vec![0u8; (w * h) as usize];
            render_grid_in_clip(&mut reference, w, h, new_rect, new_badge, full);
            assert_eq!(
                incremental, reference,
                "dirty-rect frame diverged from full redraw at drag point ({x}, {y})"
            );

            prev_rect = new_rect;
            prev_badge = new_badge;
        }
    }

    #[test]
    fn r8_small_4k_drag_touches_tiny_fraction_of_screen() {
        let (w, h) = (3840, 2160);
        let old_r = LocalRect {
            left: 600,
            top: 400,
            right: 1600,
            bottom: 1100,
        };
        let new_r = LocalRect {
            left: 600,
            top: 400,
            right: 1612,
            bottom: 1108,
        };
        let old_b = compute_badge_rect(old_r, 90, 26, w, h);
        let new_b = compute_badge_rect(new_r, 90, 26, w, h);
        let dirty = compute_drag_dirty_rects(old_r, new_r, Some(old_b), Some(new_b), w, h);

        let painted_pixels: i64 = dirty
            .iter()
            .map(|r| i64::from(r.width()) * i64::from(r.height()))
            .sum();
        let full_pixels = i64::from(w) * i64::from(h);
        // Should paint less than 1% of the 4K screen on a small drag
        assert!(
            painted_pixels * 100 < full_pixels,
            "expected <1% painted area, got {painted_pixels} / {full_pixels}"
        );
    }
}
