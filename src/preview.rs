use crate::config::APP_NAME;
use crate::util::to_wide;
use crate::webp_enc::{
    ImageData, composite_checkerboard_bgra, decode_webp_bgra, encode_lossless_webp,
    encode_lossy_webp, image_to_display_bgra, resize_image, scaled_dimensions,
};
use crate::worker::JobSource;
use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use windows_sys::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BeginPaint, BitBlt, CLEARTYPE_QUALITY,
    CLIP_DEFAULT_PRECIS, COLORONCOLOR, CreateCompatibleBitmap, CreateCompatibleDC,
    CreateDIBSection, CreateFontW, CreatePen, CreateSolidBrush, DEFAULT_CHARSET, DEFAULT_PITCH,
    DIB_RGB_COLORS, DT_CENTER, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_RIGHT, DT_SINGLELINE,
    DT_VCENTER, DeleteDC, DeleteObject, DrawTextW, Ellipse, EndPaint, FF_SWISS, FillRect,
    GetMonitorInfoW, HALFTONE, HBITMAP, HDC, HFONT, HGDIOBJ, InvalidateRect,
    MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint, OUT_DEFAULT_PRECIS, PAINTSTRUCT,
    PS_SOLID, RoundRect, SRCCOPY, SelectObject, SetBkMode, SetBrushOrgEx, SetStretchBltMode,
    SetTextColor, StretchBlt, TRANSPARENT,
};
use windows_sys::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, SetFocus, TME_LEAVE, TRACKMOUSEEVENT,
    TrackMouseEvent, VK_ESCAPE, VK_LEFT, VK_RETURN, VK_RIGHT, VK_SHIFT, VK_SPACE,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CS_DBLCLKS, CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DestroyWindow,
    GWLP_USERDATA, GetClientRect, GetCursorPos, GetWindowLongPtrW, HICON, IDC_ARROW, IDC_HAND,
    IDC_SIZEALL, IMAGE_ICON, IsWindow, LR_DEFAULTCOLOR, LoadCursorW, LoadImageW, MINMAXINFO,
    PostMessageW, RegisterClassExW, SW_SHOWNORMAL, SWP_NOACTIVATE, SWP_NOZORDER, SetCursor,
    SetForegroundWindow, SetWindowLongPtrW, SetWindowPos, SetWindowTextW, ShowWindow, WM_APP,
    WM_CAPTURECHANGED, WM_CLOSE, WM_DPICHANGED, WM_ERASEBKGND, WM_GETMINMAXINFO, WM_KEYDOWN,
    WM_KEYUP, WM_KILLFOCUS, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE,
    WM_MOUSEWHEEL, WM_NCDESTROY, WM_PAINT, WM_SETCURSOR, WM_SIZE, WNDCLASSEXW,
    WS_OVERLAPPEDWINDOW,
};

pub const WM_APP_PREVIEW_COMPLETE: u32 = WM_APP + 4;
const WM_PREVIEW_UPDATE: u32 = WM_APP + 20;
const WM_MOUSELEAVE: u32 = 0x02A3;

const PREVIEW_CLASS: &str = "WebPShotPreviewWindowClass";
const SCALE_OPTIONS: [u8; 4] = [100, 75, 50, 25];

const MIN_CLIENT_W_DIP: i32 = 660;
const MIN_CLIENT_H_DIP: i32 = 430;
const BAR_HEIGHT_DIP: i32 = 96;

// Dark studio color palette (COLORREF = 0x00BBGGRR)
const fn rgb(r: u8, g: u8, b: u8) -> u32 {
    (r as u32) | ((g as u32) << 8) | ((b as u32) << 16)
}

const COL_CANVAS_BG: u32 = rgb(20, 20, 24);
const COL_FRAME_BORDER: u32 = rgb(58, 58, 68);
const COL_BAR_BG: u32 = rgb(30, 30, 35);
const COL_BAR_SEP: u32 = rgb(52, 52, 60);
const COL_BTN_BG: u32 = rgb(46, 46, 54);
const COL_BTN_HOVER: u32 = rgb(60, 60, 70);
const COL_BTN_BORDER: u32 = rgb(74, 74, 86);
const COL_ACCENT: u32 = rgb(59, 130, 246);
const COL_ACCENT_HOVER: u32 = rgb(37, 99, 235);
const COL_ACCENT_MUTED: u32 = rgb(45, 78, 130);
const COL_TRACK_BG: u32 = rgb(58, 58, 68);
const COL_TRACK_DIM: u32 = rgb(94, 94, 108);
const COL_THUMB: u32 = rgb(244, 244, 248);
const COL_TEXT_PRIMARY: u32 = rgb(244, 244, 248);
const COL_TEXT_MUTED: u32 = rgb(164, 164, 178);
const COL_TEXT_GREEN: u32 = rgb(74, 222, 128);
const COL_TEXT_BLUE: u32 = rgb(147, 197, 253);
const COL_TEXT_AMBER: u32 = rgb(251, 191, 36);
const COL_LOSSLESS_RED: u32 = rgb(220, 76, 76);
const COL_BAR_TRACK: u32 = rgb(42, 42, 50);
const COL_BADGE_BG: u32 = rgb(26, 26, 32);

#[derive(Debug, Clone)]
pub struct PreviewConfig {
    pub initial_quality: u8,
    pub fast_effort: u8,
    pub final_effort: u8,
}

#[derive(Debug, Clone)]
pub struct PreviewResult {
    pub source: JobSource,
    pub bytes: Vec<u8>,
    pub used_lossless: bool,
}

#[derive(Debug, Clone)]
pub enum PreviewOutcome {
    Accepted(PreviewResult),
    Cancelled,
}

/// Handle to an open modeless preview window. Dropping it closes the window cleanly and joins
/// its background encoding worker thread without posting a completion message to the owner.
pub struct PreviewSession {
    hwnd: HWND,
    outcome: Arc<Mutex<Option<PreviewOutcome>>>,
    suppress_notify: Arc<AtomicBool>,
}

impl PreviewSession {
    pub fn open(
        hinstance: HINSTANCE,
        owner_hwnd: HWND,
        source: JobSource,
        image: ImageData,
        cfg: PreviewConfig,
    ) -> Result<Self, String> {
        register_preview_class(hinstance);

        let orig_w = image.width;
        let orig_h = image.height;
        let initial_orig_bgra = image_to_display_bgra(&image);
        let initial_orig_dib = DibSurface::from_bgra(orig_w, orig_h, &initial_orig_bgra)?;

        let outcome = Arc::new(Mutex::new(None));
        let suppress_notify = Arc::new(AtomicBool::new(false));

        let (initial_rect, dpi) = compute_initial_window_rect(orig_w, orig_h, 96);

        let title = to_wide(&window_title(orig_w, orig_h, 100));
        let class_name = to_wide(PREVIEW_CLASS);

        // Create hidden first so we can attach state & dark titlebar before first paint
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                class_name.as_ptr(),
                title.as_ptr(),
                WS_OVERLAPPEDWINDOW,
                initial_rect.left,
                initial_rect.top,
                initial_rect.right - initial_rect.left,
                initial_rect.bottom - initial_rect.top,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                hinstance,
                std::ptr::null(),
            )
        };
        if hwnd.is_null() {
            return Err("CreateWindowExW failed for preview window".to_string());
        }

        // Enable native Windows 11 dark titlebar
        let dark: i32 = 1;
        unsafe {
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE as u32,
                (&dark as *const i32).cast::<c_void>(),
                std::mem::size_of::<i32>() as u32,
            );
        }

        let actual_dpi = unsafe {
            let d = GetDpiForWindow(hwnd);
            if d == 0 { dpi } else { d as i32 }
        };
        if actual_dpi != dpi {
            let (dpi_rect, _) = compute_initial_window_rect(orig_w, orig_h, actual_dpi);
            unsafe {
                let _ = SetWindowPos(
                    hwnd,
                    std::ptr::null_mut(),
                    dpi_rect.left,
                    dpi_rect.top,
                    dpi_rect.right - dpi_rect.left,
                    dpi_rect.bottom - dpi_rect.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
        }

        let worker = PreviewWorker::spawn(hwnd, image);

        let initial_quality = cfg.initial_quality.clamp(1, 100);
        let fast_effort = cfg.fast_effort.clamp(0, 6);
        let final_effort = cfg.final_effort.clamp(0, 6).max(fast_effort);

        let mut state = PreviewState {
            hwnd,
            owner_hwnd,
            source,
            orig_w,
            orig_h,
            dpi: actual_dpi,
            scale_percent: 100,
            quality: initial_quality,
            lossless: false,
            fast_effort,
            final_effort,
            current_seq: 0,
            encoded_bytes: None,
            encoded_is_final: false,
            encoded_seq: 0,
            encoded_lossless: false,
            encoded_quality: initial_quality,
            encoded_width: orig_w,
            encoded_height: orig_h,
            lossless_100_bytes: None,
            lossless_ref_bytes: None,
            last_error: None,
            accept_pending: false,
            show_original_key: false,
            show_original_btn: false,
            zoom: ZoomMode::Fit,
            pan_x: 0.0,
            pan_y: 0.0,
            drag: DragMode::None,
            hover: HitTarget::None,
            tracking_mouse: false,
            compressed_dib: None,
            original_dib: Some(initial_orig_dib),
            worker,
            outcome: Arc::clone(&outcome),
            suppress_notify: Arc::clone(&suppress_notify),
            notified_owner: false,
        };

        // Kick off initial encode (auto-picks lossless vs lossy whichever is smaller)
        state.dispatch_encode(true, false);

        let state_ptr = Box::into_raw(Box::new(RefCell::new(state)));
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);
            ShowWindow(hwnd, SW_SHOWNORMAL);
            let _ = SetForegroundWindow(hwnd);
            let _ = SetFocus(hwnd);
            let _ = InvalidateRect(hwnd, std::ptr::null(), 0);
        }

        Ok(Self {
            hwnd,
            outcome,
            suppress_notify,
        })
    }

    pub fn take_outcome(&self) -> Option<PreviewOutcome> {
        self.outcome.lock().expect("outcome mutex poisoned").take()
    }

    pub fn close_silently(&mut self) {
        self.suppress_notify.store(true, Ordering::Release);
        if !self.hwnd.is_null() && unsafe { IsWindow(self.hwnd) != 0 } {
            unsafe {
                let _ = DestroyWindow(self.hwnd);
            }
        }
        self.hwnd = std::ptr::null_mut();
    }
}

impl Drop for PreviewSession {
    fn drop(&mut self) {
        self.close_silently();
    }
}

fn register_preview_class(hinstance: HINSTANCE) {
    static REGISTERED: std::sync::Once = std::sync::Once::new();
    REGISTERED.call_once(|| {
        let class_name = to_wide(PREVIEW_CLASS);
        // SAFETY: Registers a window class once for the process lifetime.
        unsafe {
            let icon_lg = LoadImageW(
                hinstance,
                1usize as *const u16,
                IMAGE_ICON,
                32,
                32,
                LR_DEFAULTCOLOR,
            ) as HICON;
            let icon_sm = LoadImageW(
                hinstance,
                1usize as *const u16,
                IMAGE_ICON,
                16,
                16,
                LR_DEFAULTCOLOR,
            ) as HICON;
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: CS_DBLCLKS | CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(preview_wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinstance,
                hIcon: icon_lg,
                hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
                hbrBackground: std::ptr::null_mut(),
                lpszMenuName: std::ptr::null(),
                lpszClassName: class_name.as_ptr(),
                hIconSm: icon_sm,
            };
            RegisterClassExW(&wc);
        }
    });
}

fn compute_initial_window_rect(img_w: u32, img_h: u32, dpi: i32) -> (RECT, i32) {
    let mut pt = POINT { x: 0, y: 0 };
    unsafe {
        let _ = GetCursorPos(&mut pt);
    }
    let work = unsafe {
        let mon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            rcMonitor: RECT {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            },
            rcWork: RECT {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1040,
            },
            dwFlags: 0,
        };
        if !mon.is_null() && GetMonitorInfoW(mon, &mut mi) != 0 {
            mi.rcWork
        } else {
            mi.rcWork
        }
    };

    let work_w = (work.right - work.left).max(700);
    let work_h = (work.bottom - work.top).max(500);
    let max_win_w = (work_w * 85) / 100;
    let max_win_h = (work_h * 85) / 100;

    let min_w = dip(MIN_CLIENT_W_DIP, dpi);
    let min_h = dip(MIN_CLIENT_H_DIP, dpi);
    let bar_h = dip(BAR_HEIGHT_DIP, dpi);
    let pad = dip(32, dpi);
    let want_client_w = (img_w as i32 + pad).clamp(min_w, (max_win_w - dip(20, dpi)).max(min_w));
    let want_client_h =
        (img_h as i32 + pad + bar_h).clamp(min_h, (max_win_h - dip(40, dpi)).max(min_h));

    let mut wr = RECT {
        left: 0,
        top: 0,
        right: want_client_w,
        bottom: want_client_h,
    };
    unsafe {
        let _ = AdjustWindowRectExForDpi(&mut wr, WS_OVERLAPPEDWINDOW, 0, 0, dpi as u32);
    }
    let win_w = (wr.right - wr.left).min(max_win_w);
    let win_h = (wr.bottom - wr.top).min(max_win_h);
    let left = work.left + (work_w - win_w) / 2;
    let top = work.top + (work_h - win_h) / 2;

    (
        RECT {
            left,
            top,
            right: left + win_w,
            bottom: top + win_h,
        },
        dpi,
    )
}

fn window_title(w: u32, h: u32, scale_percent: u8) -> String {
    if scale_percent < 100 {
        format!("{APP_NAME} Preview — {w}×{h} ({scale_percent}%)")
    } else {
        format!("{APP_NAME} Preview — {w}×{h}")
    }
}

/// Format byte sizes cleanly for the preview readout.
pub fn format_bytes(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 100 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else if bytes < 1024 * 1024 {
        format!("{:.0} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.2} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

// ---------------------------------------------------------------------------
// Background preview worker (scale cache + lossless cache + 2-pass encoder)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct PreviewJob {
    seq: u64,
    scale_percent: u8,
    quality: u8,
    lossless: bool,
    auto_pick_initial: bool,
    fast_effort: u8,
    final_effort: u8,
    dragging: bool,
}

struct PreviewUpdate {
    seq: u64,
    width: u32,
    height: u32,
    used_lossless: bool,
    quality: u8,
    is_final: bool,
    encoded_bytes: Vec<u8>,
    compressed_bgra: Vec<u8>,
    original_bgra: Option<Vec<u8>>,
    lossless_ref_bytes: Option<usize>,
    auto_picked_lossless: Option<bool>,
    error: Option<String>,
}

struct WorkerShared {
    pending: Option<PreviewJob>,
    latest_update: Option<PreviewUpdate>,
    shutdown: bool,
}

struct PreviewWorker {
    latest_seq: Arc<AtomicU64>,
    shared: Arc<(Mutex<WorkerShared>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}

impl PreviewWorker {
    fn spawn(hwnd: HWND, original: ImageData) -> Self {
        let latest_seq = Arc::new(AtomicU64::new(0));
        let shared = Arc::new((
            Mutex::new(WorkerShared {
                pending: None,
                latest_update: None,
                shutdown: false,
            }),
            Condvar::new(),
        ));

        let w_seq = Arc::clone(&latest_seq);
        let w_shared = Arc::clone(&shared);
        let hwnd_raw = hwnd as usize;

        let handle = thread::Builder::new()
            .name("webpshot-preview".to_string())
            .spawn(move || {
                run_preview_worker(original, w_seq, w_shared, move || {
                    // SAFETY: `shutdown()` joins this thread in `WM_NCDESTROY` before `hwnd` dies.
                    unsafe {
                        let _ = PostMessageW(hwnd_raw as HWND, WM_PREVIEW_UPDATE, 0, 0);
                    }
                });
            })
            .expect("failed to spawn preview worker thread");

        Self {
            latest_seq,
            shared,
            thread: Some(handle),
        }
    }

    fn submit(&self, job: PreviewJob) {
        self.latest_seq.store(job.seq, Ordering::Release);
        let (lock, cv) = &*self.shared;
        let mut guard = lock.lock().expect("preview worker mutex poisoned");
        if guard.shutdown {
            return;
        }
        guard.pending = Some(job);
        cv.notify_one();
    }

    fn take_update(&self) -> Option<PreviewUpdate> {
        let (lock, _) = &*self.shared;
        let mut guard = lock.lock().expect("preview worker mutex poisoned");
        guard.latest_update.take()
    }

    fn shutdown(&mut self) {
        self.latest_seq.store(u64::MAX, Ordering::Release);
        {
            let (lock, cv) = &*self.shared;
            let mut guard = lock.lock().expect("preview worker mutex poisoned");
            guard.shutdown = true;
            guard.pending = None;
            guard.latest_update = None;
            cv.notify_all();
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for PreviewWorker {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn run_preview_worker(
    original: ImageData,
    latest_seq: Arc<AtomicU64>,
    shared: Arc<(Mutex<WorkerShared>, Condvar)>,
    notify_ui: impl Fn(),
) {
    let mut scaled_cache: HashMap<u8, (ImageData, Vec<u8>)> = HashMap::new();
    let mut lossless_cache: HashMap<(u8, u8), Vec<u8>> = HashMap::new();
    let mut last_sent_orig_scale: Option<u8> = Some(100);

    let orig_bgra = image_to_display_bgra(&original);
    scaled_cache.insert(100, (original, orig_bgra));

    let is_cancelled = |seq: u64| latest_seq.load(Ordering::Acquire) != seq;

    let publish = |update: PreviewUpdate| {
        let (lock, _) = &*shared;
        let mut guard = lock.lock().expect("preview worker mutex poisoned");
        if guard.shutdown {
            return;
        }
        guard.latest_update = Some(update);
        drop(guard);
        notify_ui();
    };

    loop {
        let job = {
            let (lock, cv) = &*shared;
            let mut guard = lock.lock().expect("preview worker mutex poisoned");
            while guard.pending.is_none() && !guard.shutdown {
                guard = cv.wait(guard).expect("preview worker condvar poisoned");
            }
            if guard.shutdown {
                break;
            }
            guard.pending.take()
        };

        let Some(job) = job else {
            continue;
        };
        if is_cancelled(job.seq) {
            continue;
        }

        // 1. Ensure scaled image is cached
        if !scaled_cache.contains_key(&job.scale_percent) {
            let base = &scaled_cache.get(&100).expect("100% scale always cached").0;
            match resize_image(base, job.scale_percent) {
                Ok(resized) => {
                    let bgra = image_to_display_bgra(&resized);
                    scaled_cache.insert(job.scale_percent, (resized, bgra));
                }
                Err(e) => {
                    publish(PreviewUpdate {
                        seq: job.seq,
                        width: base.width,
                        height: base.height,
                        used_lossless: job.lossless,
                        quality: job.quality,
                        is_final: true,
                        encoded_bytes: Vec::new(),
                        compressed_bgra: Vec::new(),
                        original_bgra: None,
                        lossless_ref_bytes: None,
                        auto_picked_lossless: None,
                        error: Some(e),
                    });
                    continue;
                }
            }
        }
        if is_cancelled(job.seq) {
            continue;
        }

        let (scaled_img, scaled_orig_bgra) = scaled_cache
            .get(&job.scale_percent)
            .expect("scaled image cached");
        let w = scaled_img.width;
        let h = scaled_img.height;

        let mut orig_to_send = if last_sent_orig_scale != Some(job.scale_percent) {
            Some(scaled_orig_bgra.clone())
        } else {
            None
        };

        let need_two_pass = !job.dragging && job.final_effort > job.fast_effort;
        let first_effort = if job.dragging || need_two_pass {
            job.fast_effort
        } else {
            job.final_effort
        };

        // 2. Fast pass (or only pass if dragging / final_effort == fast_effort)
        let fast_result: Result<(Vec<u8>, bool, Option<usize>, Option<bool>), String> =
            if job.auto_pick_initial {
                // Encode fast lossless and fast lossy in parallel and pick whichever is smaller
                let (ll_res, ls_res) = std::thread::scope(|s| {
                    let ls_h = s.spawn(|| encode_lossy_webp(scaled_img, job.quality, first_effort));
                    let ll = encode_lossless_webp(scaled_img, first_effort);
                    let ls = ls_h
                        .join()
                        .unwrap_or_else(|_| Err("Lossy encoder panicked".to_string()));
                    (ll, ls)
                });
                match (ll_res, ls_res) {
                    (Ok(ll), Ok(ls)) => {
                        let ll_len = ll.len();
                        let pick_ll = ll_len <= ls.len();
                        lossless_cache.insert((job.scale_percent, first_effort), ll.clone());
                        if pick_ll {
                            Ok((ll, true, Some(ll_len), Some(true)))
                        } else {
                            Ok((ls, false, Some(ll_len), Some(false)))
                        }
                    }
                    (Ok(ll), Err(_)) => {
                        let ll_len = ll.len();
                        lossless_cache.insert((job.scale_percent, first_effort), ll.clone());
                        Ok((ll, true, Some(ll_len), Some(true)))
                    }
                    (Err(_), Ok(ls)) => Ok((ls, false, None, Some(false))),
                    (Err(e1), Err(e2)) => Err(format!("{e1}; {e2}")),
                }
            } else if job.lossless {
                let bytes = if let Some(cached) =
                    lossless_cache.get(&(job.scale_percent, first_effort))
                {
                    Ok(cached.clone())
                } else {
                    encode_lossless_webp(scaled_img, first_effort).inspect(|b| {
                        lossless_cache.insert((job.scale_percent, first_effort), b.clone());
                    })
                };
                bytes.map(|b| {
                    let len = b.len();
                    (b, true, Some(len), None)
                })
            } else {
                // Lossy mode: also ensure a lossless reference size exists for this scale
                let cached_ll_len = lossless_cache
                    .get(&(job.scale_percent, job.final_effort))
                    .or_else(|| lossless_cache.get(&(job.scale_percent, job.fast_effort)))
                    .map(|b| b.len());

                if let Some(ll_len) = cached_ll_len {
                    encode_lossy_webp(scaled_img, job.quality, first_effort)
                        .map(|ls| (ls, false, Some(ll_len), None))
                } else {
                    let (ll_res, ls_res) = std::thread::scope(|s| {
                        let ls_h =
                            s.spawn(|| encode_lossy_webp(scaled_img, job.quality, first_effort));
                        let ll = encode_lossless_webp(scaled_img, job.fast_effort);
                        let ls = ls_h
                            .join()
                            .unwrap_or_else(|_| Err("Lossy encoder panicked".to_string()));
                        (ll, ls)
                    });
                    let ll_len = if let Ok(ll) = ll_res {
                        let len = ll.len();
                        lossless_cache.insert((job.scale_percent, job.fast_effort), ll);
                        Some(len)
                    } else {
                        None
                    };
                    ls_res.map(|ls| (ls, false, ll_len, None))
                }
            };

        if is_cancelled(job.seq) {
            continue;
        }

        let (fast_bytes, active_lossless, mut ll_ref, auto_picked) = match fast_result {
            Ok(v) => v,
            Err(e) => {
                publish(PreviewUpdate {
                    seq: job.seq,
                    width: w,
                    height: h,
                    used_lossless: job.lossless,
                    quality: job.quality,
                    is_final: true,
                    encoded_bytes: Vec::new(),
                    compressed_bgra: Vec::new(),
                    original_bgra: orig_to_send.take(),
                    lossless_ref_bytes: None,
                    auto_picked_lossless: None,
                    error: Some(e),
                });
                continue;
            }
        };

        let decoded_fast = decode_for_display(&fast_bytes, w, h, active_lossless, scaled_orig_bgra);
        if is_cancelled(job.seq) {
            continue;
        }

        let fast_is_final = !job.dragging && first_effort >= job.final_effort;
        let sent_orig = orig_to_send.take();
        if sent_orig.is_some() {
            last_sent_orig_scale = Some(job.scale_percent);
        }

        match decoded_fast {
            Ok(bgra) => {
                publish(PreviewUpdate {
                    seq: job.seq,
                    width: w,
                    height: h,
                    used_lossless: active_lossless,
                    quality: job.quality,
                    is_final: fast_is_final,
                    encoded_bytes: fast_bytes,
                    compressed_bgra: bgra,
                    original_bgra: sent_orig,
                    lossless_ref_bytes: ll_ref,
                    auto_picked_lossless: auto_picked,
                    error: None,
                });
            }
            Err(e) => {
                publish(PreviewUpdate {
                    seq: job.seq,
                    width: w,
                    height: h,
                    used_lossless: active_lossless,
                    quality: job.quality,
                    is_final: true,
                    encoded_bytes: fast_bytes,
                    compressed_bgra: Vec::new(),
                    original_bgra: sent_orig,
                    lossless_ref_bytes: ll_ref,
                    auto_picked_lossless: auto_picked,
                    error: Some(e),
                });
                continue;
            }
        }

        // 3. High-effort final pass when settled (not dragging)
        if !need_two_pass || is_cancelled(job.seq) {
            continue;
        }

        let final_bytes_res = if active_lossless {
            if let Some(cached) = lossless_cache.get(&(job.scale_percent, job.final_effort)) {
                Ok(cached.clone())
            } else {
                encode_lossless_webp(scaled_img, job.final_effort).inspect(|b| {
                    lossless_cache.insert((job.scale_percent, job.final_effort), b.clone());
                })
            }
        } else {
            encode_lossy_webp(scaled_img, job.quality, job.final_effort)
        };

        if is_cancelled(job.seq) {
            continue;
        }

        match final_bytes_res {
            Ok(final_bytes) => {
                if active_lossless {
                    ll_ref = Some(final_bytes.len());
                }
                let decoded_final =
                    decode_for_display(&final_bytes, w, h, active_lossless, scaled_orig_bgra);
                if is_cancelled(job.seq) {
                    continue;
                }
                match decoded_final {
                    Ok(bgra) => {
                        publish(PreviewUpdate {
                            seq: job.seq,
                            width: w,
                            height: h,
                            used_lossless: active_lossless,
                            quality: job.quality,
                            is_final: true,
                            encoded_bytes: final_bytes,
                            compressed_bgra: bgra,
                            original_bgra: None,
                            lossless_ref_bytes: ll_ref,
                            auto_picked_lossless: None,
                            error: None,
                        });
                    }
                    Err(e) => {
                        publish(PreviewUpdate {
                            seq: job.seq,
                            width: w,
                            height: h,
                            used_lossless: active_lossless,
                            quality: job.quality,
                            is_final: true,
                            encoded_bytes: final_bytes,
                            compressed_bgra: Vec::new(),
                            original_bgra: None,
                            lossless_ref_bytes: ll_ref,
                            auto_picked_lossless: None,
                            error: Some(e),
                        });
                    }
                }
            }
            Err(e) => {
                publish(PreviewUpdate {
                    seq: job.seq,
                    width: w,
                    height: h,
                    used_lossless: active_lossless,
                    quality: job.quality,
                    is_final: true,
                    encoded_bytes: Vec::new(),
                    compressed_bgra: Vec::new(),
                    original_bgra: None,
                    lossless_ref_bytes: ll_ref,
                    auto_picked_lossless: None,
                    error: Some(e),
                });
            }
        }
    }
}

fn decode_for_display(
    webp_bytes: &[u8],
    expected_w: u32,
    expected_h: u32,
    used_lossless: bool,
    orig_bgra: &[u8],
) -> Result<Vec<u8>, String> {
    if used_lossless {
        // Lossless WebP decodes bit-for-bit identical to the input image
        return Ok(orig_bgra.to_vec());
    }
    let (dw, dh, mut bgra) = decode_webp_bgra(webp_bytes)?;
    if dw != expected_w || dh != expected_h {
        return Err(format!(
            "Decoded WebP dimensions ({dw}x{dh}) did not match expected ({expected_w}x{expected_h})"
        ));
    }
    composite_checkerboard_bgra(&mut bgra, dw, dh);
    Ok(bgra)
}

// ---------------------------------------------------------------------------
// GDI DIB Surface
// ---------------------------------------------------------------------------

struct DibSurface {
    hdc: HDC,
    bmp: HBITMAP,
    old: HGDIOBJ,
    width: i32,
    height: i32,
}

impl DibSurface {
    fn from_bgra(width: u32, height: u32, bgra: &[u8]) -> Result<Self, String> {
        let expected = (width as usize)
            .checked_mul(height as usize)
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| "DIB size overflow".to_string())?;
        if bgra.len() < expected {
            return Err("BGRA buffer shorter than DIB dimensions".to_string());
        }

        // SAFETY: Allocates a 32-bit top-down BGRA DIB section and copies validated pixel bytes.
        unsafe {
            let hdc = CreateCompatibleDC(std::ptr::null_mut());
            if hdc.is_null() {
                return Err("CreateCompatibleDC failed".to_string());
            }
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width as i32,
                    biHeight: -(height as i32), // top-down
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB,
                    biSizeImage: 0,
                    biXPelsPerMeter: 0,
                    biYPelsPerMeter: 0,
                    biClrUsed: 0,
                    biClrImportant: 0,
                },
                bmiColors: [Default::default(); 1],
            };
            let mut bits: *mut c_void = std::ptr::null_mut();
            let bmp = CreateDIBSection(hdc, &bmi, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0);
            if bmp.is_null() || bits.is_null() {
                DeleteDC(hdc);
                return Err("CreateDIBSection failed".to_string());
            }
            let old = SelectObject(hdc, bmp as HGDIOBJ);
            std::ptr::copy_nonoverlapping(bgra.as_ptr(), bits.cast::<u8>(), expected);

            Ok(Self {
                hdc,
                bmp,
                old,
                width: width as i32,
                height: height as i32,
            })
        }
    }
}

impl Drop for DibSurface {
    fn drop(&mut self) {
        // SAFETY: Restores previous bitmap and releases owned GDI objects.
        unsafe {
            SelectObject(self.hdc, self.old);
            DeleteObject(self.bmp as HGDIOBJ);
            DeleteDC(self.hdc);
        }
    }
}

// ---------------------------------------------------------------------------
// UI State, Layout & Hit Testing
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq)]
enum ZoomMode {
    Fit,
    Custom(f64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DragMode {
    None,
    Slider,
    OriginalHold,
    Pan { start_x: i32, start_y: i32, orig_pan_x: i32, orig_pan_y: i32 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HitTarget {
    None,
    Viewport,
    ZoomBadge,
    Slider,
    LosslessBtn,
    OriginalBtn,
    ScaleBtn(u8),
    CancelBtn,
    AcceptBtn,
}

#[derive(Debug, Clone, Copy)]
struct UiRect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

impl UiRect {
    fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self {
            left: x,
            top: y,
            right: x + w.max(0),
            bottom: y + h.max(0),
        }
    }

    fn width(self) -> i32 {
        (self.right - self.left).max(0)
    }

    fn height(self) -> i32 {
        (self.bottom - self.top).max(0)
    }

    fn contains(self, x: i32, y: i32) -> bool {
        x >= self.left && x < self.right && y >= self.top && y < self.bottom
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

struct Layout {
    viewport: UiRect,
    zoom_badge: UiRect,
    bar: UiRect,
    quality_label: UiRect,
    slider_hit: UiRect,
    slider_track: UiRect,
    quality_value: UiRect,
    lossless_btn: UiRect,
    original_btn: UiRect,
    scale_btns: [(u8, UiRect); 4],
    stats_rect: UiRect,
    cancel_btn: UiRect,
    accept_btn: UiRect,
}

fn dip(val: i32, dpi: i32) -> i32 {
    ((val * dpi) + 48) / 96
}

fn compute_layout(client_w: i32, client_h: i32, dpi: i32) -> Layout {
    let s = |v: i32| dip(v, dpi);
    let bar_h = s(BAR_HEIGHT_DIP);
    let bar_top = (client_h - bar_h).max(0);
    let pad_x = s(16);
    let gap = s(8);

    let viewport = UiRect::new(0, 0, client_w, bar_top);
    let bar = UiRect::new(0, bar_top, client_w, client_h - bar_top);

    let badge_w = s(92);
    let badge_h = s(24);
    let zoom_badge = UiRect::new(
        (client_w - badge_w - s(12)).max(s(12)),
        s(12),
        badge_w,
        badge_h,
    );

    // Row 1: Quality [====o====]  75  [Lossless]  [Original (Space)]
    let row1_y = bar_top + s(12);
    let row1_h = s(30);

    let q_label_w = s(52);
    let quality_label = UiRect::new(pad_x, row1_y, q_label_w, row1_h);

    let orig_w = s(124);
    let ll_w = s(78);
    let q_val_w = s(34);

    let orig_x = (client_w - pad_x - orig_w).max(pad_x);
    let original_btn = UiRect::new(orig_x, row1_y, orig_w, row1_h);

    let ll_x = (orig_x - gap - ll_w).max(pad_x);
    let lossless_btn = UiRect::new(ll_x, row1_y, ll_w, row1_h);

    let q_val_x = (ll_x - gap - q_val_w).max(pad_x);
    let quality_value = UiRect::new(q_val_x, row1_y, q_val_w, row1_h);

    let slider_x = quality_label.right + gap;
    let slider_right = (q_val_x - gap).max(slider_x + s(60));
    let slider_hit = UiRect::new(slider_x, row1_y, slider_right - slider_x, row1_h);
    let thumb_pad = s(8);
    let track_h = s(6);
    let track_y = row1_y + (row1_h - track_h) / 2;
    let slider_track = UiRect::new(
        slider_hit.left + thumb_pad,
        track_y,
        (slider_hit.width() - thumb_pad * 2).max(20),
        track_h,
    );

    // Row 2: [100%] [75%] [50%] [25%]   38.4 KB · ...   [Cancel] [Accept]
    let row2_y = bar_top + s(52);
    let row2_h = s(32);

    let scale_w = s(46);
    let scale_gap = s(4);
    let mut sx = pad_x;
    let mut scale_btns = [(100u8, UiRect::new(0, 0, 0, 0)); 4];
    for (idx, &pct) in SCALE_OPTIONS.iter().enumerate() {
        scale_btns[idx] = (pct, UiRect::new(sx, row2_y, scale_w, row2_h));
        sx += scale_w + scale_gap;
    }

    let accept_w = s(96);
    let cancel_w = s(76);
    let accept_x = (client_w - pad_x - accept_w).max(pad_x);
    let accept_btn = UiRect::new(accept_x, row2_y, accept_w, row2_h);
    let cancel_x = (accept_x - gap - cancel_w).max(pad_x);
    let cancel_btn = UiRect::new(cancel_x, row2_y, cancel_w, row2_h);

    let stats_x = sx + s(8);
    let stats_w = (cancel_x - gap - stats_x).max(0);
    let stats_rect = UiRect::new(stats_x, row2_y, stats_w, row2_h);

    Layout {
        viewport,
        zoom_badge,
        bar,
        quality_label,
        slider_hit,
        slider_track,
        quality_value,
        lossless_btn,
        original_btn,
        scale_btns,
        stats_rect,
        cancel_btn,
        accept_btn,
    }
}

fn quality_from_slider_x(track: UiRect, x: i32) -> u8 {
    let w = track.width().max(1) as f64;
    let t = ((x - track.left) as f64 / w).clamp(0.0, 1.0);
    (1.0 + t * 99.0).round().clamp(1.0, 100.0) as u8
}

fn slider_thumb_x(track: UiRect, quality: u8) -> i32 {
    let t = ((quality.clamp(1, 100) - 1) as f64) / 99.0;
    track.left + (t * track.width() as f64).round() as i32
}

struct PreviewState {
    hwnd: HWND,
    owner_hwnd: HWND,
    source: JobSource,
    orig_w: u32,
    orig_h: u32,
    dpi: i32,
    scale_percent: u8,
    quality: u8,
    lossless: bool,
    fast_effort: u8,
    final_effort: u8,
    current_seq: u64,

    // Latest completed encode received from worker
    encoded_bytes: Option<Vec<u8>>,
    encoded_is_final: bool,
    encoded_seq: u64,
    encoded_lossless: bool,
    encoded_quality: u8,
    encoded_width: u32,
    encoded_height: u32,
    lossless_100_bytes: Option<usize>,
    lossless_ref_bytes: Option<usize>,
    last_error: Option<String>,

    accept_pending: bool,
    show_original_key: bool,
    show_original_btn: bool,

    zoom: ZoomMode,
    pan_x: f64,
    pan_y: f64,
    drag: DragMode,
    hover: HitTarget,
    tracking_mouse: bool,

    compressed_dib: Option<DibSurface>,
    original_dib: Option<DibSurface>,

    worker: PreviewWorker,
    outcome: Arc<Mutex<Option<PreviewOutcome>>>,
    suppress_notify: Arc<AtomicBool>,
    notified_owner: bool,
}

impl PreviewState {
    fn showing_original(&self) -> bool {
        self.show_original_key || self.show_original_btn
    }

    fn current_scaled_dims(&self) -> (u32, u32) {
        scaled_dimensions(self.orig_w, self.orig_h, self.scale_percent)
    }

    fn dispatch_encode(&mut self, auto_pick_initial: bool, dragging: bool) {
        self.current_seq += 1;
        let seq = self.current_seq;
        self.last_error = None;
        self.worker.submit(PreviewJob {
            seq,
            scale_percent: self.scale_percent,
            quality: self.quality,
            lossless: self.lossless,
            auto_pick_initial,
            fast_effort: self.fast_effort,
            final_effort: self.final_effort,
            dragging,
        });
    }

    fn set_quality(&mut self, q: u8, dragging: bool) {
        let q = q.clamp(1, 100);
        if self.quality == q && !self.lossless && !dragging && self.encoded_is_final && self.encoded_seq == self.current_seq {
            return;
        }
        self.quality = q;
        self.lossless = false;
        self.accept_pending = false;
        self.dispatch_encode(false, dragging);
    }

    fn toggle_lossless(&mut self) {
        self.lossless = !self.lossless;
        self.accept_pending = false;
        self.dispatch_encode(false, false);
    }

    fn set_scale(&mut self, pct: u8) {
        if self.scale_percent == pct {
            return;
        }
        self.scale_percent = pct;
        self.accept_pending = false;
        self.lossless_ref_bytes = None;
        self.pan_x = 0.0;
        self.pan_y = 0.0;
        self.dispatch_encode(false, false);
    }

    fn effective_zoom(&self, vp: UiRect, img_w: i32, img_h: i32) -> f64 {
        let pad = dip(24, self.dpi);
        let avail_w = (vp.width() - pad).max(32) as f64;
        let avail_h = (vp.height() - pad).max(32) as f64;
        match self.zoom {
            ZoomMode::Fit => {
                let zw = avail_w / (img_w.max(1) as f64);
                let zh = avail_h / (img_h.max(1) as f64);
                zw.min(zh).min(1.0)
            }
            ZoomMode::Custom(z) => z.clamp(0.1, 8.0),
        }
    }

    fn clamp_pan(&mut self, vp: UiRect, img_w: i32, img_h: i32) {
        let z = self.effective_zoom(vp, img_w, img_h);
        let draw_w = img_w as f64 * z;
        let draw_h = img_h as f64 * z;
        let max_px = ((draw_w - vp.width() as f64) / 2.0 + dip(24, self.dpi) as f64).max(0.0);
        let max_py = ((draw_h - vp.height() as f64) / 2.0 + dip(24, self.dpi) as f64).max(0.0);
        self.pan_x = self.pan_x.clamp(-max_px, max_px);
        self.pan_y = self.pan_y.clamp(-max_py, max_py);
    }

    fn toggle_zoom(&mut self, vp: UiRect) {
        let (w, h) = self.current_scaled_dims();
        let fit_z = {
            let pad = dip(24, self.dpi);
            let avail_w = (vp.width() - pad).max(32) as f64;
            let avail_h = (vp.height() - pad).max(32) as f64;
            (avail_w / w.max(1) as f64)
                .min(avail_h / h.max(1) as f64)
                .min(1.0)
        };
        self.pan_x = 0.0;
        self.pan_y = 0.0;
        self.zoom = match self.zoom {
            ZoomMode::Fit => {
                if (fit_z - 1.0).abs() < 0.01 {
                    ZoomMode::Custom(2.0)
                } else {
                    ZoomMode::Custom(1.0)
                }
            }
            ZoomMode::Custom(_) => ZoomMode::Fit,
        };
    }

    fn can_accept_immediately(&self) -> bool {
        self.encoded_is_final
            && self.encoded_seq == self.current_seq
            && self.encoded_bytes.as_ref().is_some_and(|b| !b.is_empty())
    }

    fn build_accept_outcome(&mut self) -> Option<PreviewOutcome> {
        let bytes = self.encoded_bytes.take()?;
        if bytes.is_empty() {
            return None;
        }
        Some(PreviewOutcome::Accepted(PreviewResult {
            source: self.source,
            bytes,
            used_lossless: self.encoded_lossless,
        }))
    }

    fn apply_update(&mut self, upd: PreviewUpdate) -> bool {
        // Ignore stale updates from superseded slider positions
        if upd.seq != self.current_seq {
            return false;
        }
        if let Some(orig_bgra) = upd.original_bgra
            && let Ok(dib) = DibSurface::from_bgra(upd.width, upd.height, &orig_bgra)
        {
            self.original_dib = Some(dib);
        }
        if let Some(picked_ll) = upd.auto_picked_lossless {
            self.lossless = picked_ll;
        }
        if let Some(ll_len) = upd.lossless_ref_bytes {
            self.lossless_ref_bytes = Some(ll_len);
            if self.scale_percent == 100 {
                self.lossless_100_bytes = Some(ll_len);
            }
        }
        if let Some(err) = upd.error {
            self.last_error = Some(err);
            self.accept_pending = false;
            return true;
        }
        if !upd.compressed_bgra.is_empty()
            && let Ok(dib) = DibSurface::from_bgra(upd.width, upd.height, &upd.compressed_bgra)
        {
            self.compressed_dib = Some(dib);
        }
        self.encoded_bytes = Some(upd.encoded_bytes);
        self.encoded_is_final = upd.is_final;
        self.encoded_seq = upd.seq;
        self.encoded_lossless = upd.used_lossless;
        self.encoded_quality = upd.quality;
        self.encoded_width = upd.width;
        self.encoded_height = upd.height;
        self.last_error = None;
        true
    }
}

fn hit_test(layout: &Layout, x: i32, y: i32) -> HitTarget {
    if layout.accept_btn.contains(x, y) {
        return HitTarget::AcceptBtn;
    }
    if layout.cancel_btn.contains(x, y) {
        return HitTarget::CancelBtn;
    }
    if layout.lossless_btn.contains(x, y) {
        return HitTarget::LosslessBtn;
    }
    if layout.original_btn.contains(x, y) {
        return HitTarget::OriginalBtn;
    }
    if layout.slider_hit.contains(x, y) {
        return HitTarget::Slider;
    }
    for (pct, rect) in layout.scale_btns {
        if rect.contains(x, y) {
            return HitTarget::ScaleBtn(pct);
        }
    }
    if layout.zoom_badge.contains(x, y) {
        return HitTarget::ZoomBadge;
    }
    if layout.viewport.contains(x, y) {
        return HitTarget::Viewport;
    }
    HitTarget::None
}

// ---------------------------------------------------------------------------
// GDI Painting (double-buffered, zero flicker)
// ---------------------------------------------------------------------------

fn create_ui_font(dpi: i32, pt: i32, bold: bool) -> HFONT {
    let height = -((pt * dpi + 36) / 72);
    let face = to_wide("Segoe UI");
    // SAFETY: Standard GDI font creation; caller destroys via DeleteObject.
    unsafe {
        CreateFontW(
            height,
            0,
            0,
            0,
            if bold { 600 } else { 400 },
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

unsafe fn fill_rect_color(hdc: HDC, r: UiRect, color: u32) {
    unsafe {
        let brush = CreateSolidBrush(color);
        let wr = r.to_win_rect();
        FillRect(hdc, &wr, brush);
        DeleteObject(brush as HGDIOBJ);
    }
}

unsafe fn draw_rounded_box(hdc: HDC, r: UiRect, radius: i32, fill: u32, border: u32) {
    unsafe {
        let brush = CreateSolidBrush(fill);
        let pen = CreatePen(PS_SOLID, 1, border);
        let old_b = SelectObject(hdc, brush as HGDIOBJ);
        let old_p = SelectObject(hdc, pen as HGDIOBJ);
        RoundRect(hdc, r.left, r.top, r.right, r.bottom, radius, radius);
        SelectObject(hdc, old_b);
        SelectObject(hdc, old_p);
        DeleteObject(brush as HGDIOBJ);
        DeleteObject(pen as HGDIOBJ);
    }
}

unsafe fn draw_text_line(hdc: HDC, r: UiRect, text: &str, color: u32, flags: u32) {
    let wide = to_wide(text);
    let mut wr = r.to_win_rect();
    unsafe {
        SetTextColor(hdc, color);
        DrawTextW(
            hdc,
            wide.as_ptr(),
            (wide.len().saturating_sub(1)) as i32,
            &mut wr,
            flags | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
        );
    }
}

fn paint_preview(hwnd: HWND, state: &mut PreviewState) {
    let mut cr = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    unsafe {
        GetClientRect(hwnd, &mut cr);
    }
    let cw = (cr.right - cr.left).max(1);
    let ch = (cr.bottom - cr.top).max(1);
    let layout = compute_layout(cw, ch, state.dpi);

    let mut ps: PAINTSTRUCT = unsafe { std::mem::zeroed() };
    let hdc_win = unsafe { BeginPaint(hwnd, &mut ps) };
    if hdc_win.is_null() {
        return;
    }

    // Double-buffer into a memory DC to eliminate any flicker while dragging
    unsafe {
        let mem_dc = CreateCompatibleDC(hdc_win);
        let mem_bmp = CreateCompatibleBitmap(hdc_win, cw, ch);
        let old_bmp = SelectObject(mem_dc, mem_bmp as HGDIOBJ);
        SetBkMode(mem_dc, TRANSPARENT as i32);

        let font_regular = create_ui_font(state.dpi, 9, false);
        let font_bold = create_ui_font(state.dpi, 9, true);
        let font_small = create_ui_font(state.dpi, 8, false);
        let font_small_bold = create_ui_font(state.dpi, 8, true);
        let old_font = SelectObject(mem_dc, font_regular as HGDIOBJ);

        // 1. Viewport background
        fill_rect_color(mem_dc, layout.viewport, COL_CANVAS_BG);

        // 2. Preview image (either uncompressed original when holding Space, or decoded WebP)
        let active_dib_info = {
            let active_dib = if state.showing_original() {
                state.original_dib.as_ref().or(state.compressed_dib.as_ref())
            } else {
                state.compressed_dib.as_ref().or(state.original_dib.as_ref())
            };
            active_dib.map(|d| (d.hdc, d.width, d.height))
        };

        let mut zoom_pct = 100i32;
        if let Some((dib_hdc, iw, ih)) = active_dib_info {
            state.clamp_pan(layout.viewport, iw, ih);
            let z = state.effective_zoom(layout.viewport, iw, ih);
            zoom_pct = (z * 100.0).round() as i32;

            let dw = ((iw as f64 * z).round() as i32).max(1);
            let dh = ((ih as f64 * z).round() as i32).max(1);
            let dx = layout.viewport.left + (layout.viewport.width() - dw) / 2 + state.pan_x.round() as i32;
            let dy = layout.viewport.top + (layout.viewport.height() - dh) / 2 + state.pan_y.round() as i32;

            // Subtle 1px frame border around the image
            let frame = UiRect::new(dx - 1, dy - 1, dw + 2, dh + 2);
            draw_rounded_box(mem_dc, frame, 0, COL_CANVAS_BG, COL_FRAME_BORDER);

            if dw == iw && dh == ih {
                BitBlt(mem_dc, dx, dy, dw, dh, dib_hdc, 0, 0, SRCCOPY);
            } else {
                // HALFTONE when downscaling for crisp text; COLORONCOLOR when zooming in (>100%)
                // so individual pixels and compression artefacts are clearly visible.
                if z < 1.0 {
                    SetStretchBltMode(mem_dc, HALFTONE as i32);
                    let _ = SetBrushOrgEx(mem_dc, 0, 0, std::ptr::null_mut());
                } else {
                    SetStretchBltMode(mem_dc, COLORONCOLOR as i32);
                }
                StretchBlt(mem_dc, dx, dy, dw, dh, dib_hdc, 0, 0, iw, ih, SRCCOPY);
            }
        }

        // 3. Viewport floating badges
        SelectObject(mem_dc, font_small as HGDIOBJ);
        if state.showing_original() {
            let badge_w = dip(176, state.dpi);
            let badge_h = dip(24, state.dpi);
            let badge = UiRect::new(dip(12, state.dpi), dip(12, state.dpi), badge_w, badge_h);
            draw_rounded_box(mem_dc, badge, dip(8, state.dpi), COL_BADGE_BG, COL_TEXT_AMBER);
            draw_text_line(mem_dc, badge, "ORIGINAL (uncompressed)", COL_TEXT_AMBER, DT_CENTER);
        }

        let zoom_text = match state.zoom {
            ZoomMode::Fit => format!("Fit ({zoom_pct}%)"),
            ZoomMode::Custom(_) => format!("{zoom_pct}%"),
        };
        let zb_fill = if state.hover == HitTarget::ZoomBadge {
            COL_BTN_HOVER
        } else {
            COL_BADGE_BG
        };
        draw_rounded_box(
            mem_dc,
            layout.zoom_badge,
            dip(8, state.dpi),
            zb_fill,
            COL_BTN_BORDER,
        );
        draw_text_line(
            mem_dc,
            layout.zoom_badge,
            &zoom_text,
            COL_TEXT_MUTED,
            DT_CENTER,
        );

        // 4. Control bar background & separator
        fill_rect_color(mem_dc, layout.bar, COL_BAR_BG);
        fill_rect_color(
            mem_dc,
            UiRect::new(layout.bar.left, layout.bar.top, layout.bar.width(), 1),
            COL_BAR_SEP,
        );

        // 5. Row 1: Quality label + Slider + Readout + Lossless + Original
        SelectObject(mem_dc, font_regular as HGDIOBJ);
        draw_text_line(
            mem_dc,
            layout.quality_label,
            "Quality",
            COL_TEXT_MUTED,
            DT_LEFT,
        );

        // Slider groove
        let track = layout.slider_track;
        let radius = track.height();
        draw_rounded_box(mem_dc, track, radius, COL_TRACK_BG, COL_TRACK_BG);

        let thumb_x = slider_thumb_x(track, state.quality);
        let fill_color = if state.lossless {
            COL_TRACK_DIM
        } else {
            COL_ACCENT
        };
        let filled = UiRect::new(
            track.left,
            track.top,
            (thumb_x - track.left).max(0),
            track.height(),
        );
        if filled.width() > 0 {
            draw_rounded_box(mem_dc, filled, radius, fill_color, fill_color);
        }

        // Slider thumb
        let thumb_r = if state.drag == DragMode::Slider || state.hover == HitTarget::Slider {
            dip(8, state.dpi)
        } else {
            dip(7, state.dpi)
        };
        let thumb_cy = track.top + track.height() / 2;
        let thumb_border = if state.lossless {
            COL_TRACK_DIM
        } else {
            COL_ACCENT
        };
        let t_brush = CreateSolidBrush(COL_THUMB);
        let t_pen = CreatePen(PS_SOLID, dip(2, state.dpi).max(1), thumb_border);
        let old_tb = SelectObject(mem_dc, t_brush as HGDIOBJ);
        let old_tp = SelectObject(mem_dc, t_pen as HGDIOBJ);
        Ellipse(
            mem_dc,
            thumb_x - thumb_r,
            thumb_cy - thumb_r,
            thumb_x + thumb_r,
            thumb_cy + thumb_r,
        );
        SelectObject(mem_dc, old_tb);
        SelectObject(mem_dc, old_tp);
        DeleteObject(t_brush as HGDIOBJ);
        DeleteObject(t_pen as HGDIOBJ);

        // Quality numeric readout
        SelectObject(mem_dc, font_bold as HGDIOBJ);
        let q_text = if state.lossless {
            "—".to_string()
        } else {
            format!("{}", state.quality)
        };
        let q_col = if state.lossless {
            COL_TEXT_MUTED
        } else {
            COL_TEXT_PRIMARY
        };
        draw_text_line(mem_dc, layout.quality_value, &q_text, q_col, DT_RIGHT);

        // Lossless button
        let btn_rad = dip(8, state.dpi);
        SelectObject(mem_dc, font_regular as HGDIOBJ);
        let (ll_fill, ll_border, ll_text) = if state.lossless {
            (COL_ACCENT, COL_ACCENT, COL_TEXT_PRIMARY)
        } else if state.hover == HitTarget::LosslessBtn {
            (COL_BTN_HOVER, COL_BTN_BORDER, COL_TEXT_PRIMARY)
        } else {
            (COL_BTN_BG, COL_BTN_BORDER, COL_TEXT_PRIMARY)
        };
        draw_rounded_box(mem_dc, layout.lossless_btn, btn_rad, ll_fill, ll_border);
        draw_text_line(mem_dc, layout.lossless_btn, "Lossless", ll_text, DT_CENTER);

        // Original (Space) hold button
        let (orig_fill, orig_border, orig_text) = if state.showing_original() {
            (COL_ACCENT_MUTED, COL_TEXT_AMBER, COL_TEXT_AMBER)
        } else if state.hover == HitTarget::OriginalBtn {
            (COL_BTN_HOVER, COL_BTN_BORDER, COL_TEXT_PRIMARY)
        } else {
            (COL_BTN_BG, COL_BTN_BORDER, COL_TEXT_MUTED)
        };
        draw_rounded_box(mem_dc, layout.original_btn, btn_rad, orig_fill, orig_border);
        draw_text_line(
            mem_dc,
            layout.original_btn,
            "Original (Space)",
            orig_text,
            DT_CENTER,
        );

        // 6. Row 2: Scale pills
        for (pct, rect) in layout.scale_btns {
            let active = state.scale_percent == pct;
            let hovered = state.hover == HitTarget::ScaleBtn(pct);
            let (fill, border, col) = if active {
                (COL_ACCENT, COL_ACCENT, COL_TEXT_PRIMARY)
            } else if hovered {
                (COL_BTN_HOVER, COL_BTN_BORDER, COL_TEXT_PRIMARY)
            } else {
                (COL_BTN_BG, COL_BTN_BORDER, COL_TEXT_MUTED)
            };
            draw_rounded_box(mem_dc, rect, btn_rad, fill, border);
            let lbl = format!("{pct}%");
            draw_text_line(mem_dc, rect, &lbl, col, DT_CENTER);
        }

        // 7. Row 2: Visual dual horizontal size bars (Proposal A: Lossless vs. Compressed)
        draw_size_bars(
            mem_dc,
            layout.stats_rect,
            state,
            font_small,
            font_small_bold,
        );

        // 8. Row 2: Cancel & Accept buttons
        SelectObject(mem_dc, font_regular as HGDIOBJ);
        let cancel_fill = if state.hover == HitTarget::CancelBtn {
            COL_BTN_HOVER
        } else {
            COL_BTN_BG
        };
        draw_rounded_box(
            mem_dc,
            layout.cancel_btn,
            btn_rad,
            cancel_fill,
            COL_BTN_BORDER,
        );
        draw_text_line(
            mem_dc,
            layout.cancel_btn,
            "Cancel",
            COL_TEXT_PRIMARY,
            DT_CENTER,
        );

        SelectObject(mem_dc, font_bold as HGDIOBJ);
        let (acc_fill, acc_label) = if state.accept_pending {
            (COL_ACCENT_MUTED, "Optimizing...")
        } else if state.hover == HitTarget::AcceptBtn {
            (COL_ACCENT_HOVER, "Accept")
        } else {
            (COL_ACCENT, "Accept")
        };
        draw_rounded_box(mem_dc, layout.accept_btn, btn_rad, acc_fill, acc_fill);
        draw_text_line(
            mem_dc,
            layout.accept_btn,
            acc_label,
            COL_TEXT_PRIMARY,
            DT_CENTER,
        );

        // Blit complete frame to window
        BitBlt(hdc_win, 0, 0, cw, ch, mem_dc, 0, 0, SRCCOPY);

        SelectObject(mem_dc, old_font);
        SelectObject(mem_dc, old_bmp);
        DeleteObject(font_regular as HGDIOBJ);
        DeleteObject(font_bold as HGDIOBJ);
        DeleteObject(font_small as HGDIOBJ);
        DeleteObject(font_small_bold as HGDIOBJ);
        DeleteObject(mem_bmp as HGDIOBJ);
        DeleteDC(mem_dc);
    }

    unsafe {
        EndPaint(hwnd, &ps);
    }
}

#[derive(Debug, Clone, PartialEq)]
struct SizeBarMetrics {
    top_ratio: f64,
    bot_ratio: f64,
    bot_bar_color: u32,
    bot_text_color: u32,
    top_label: String,
    bot_label: String,
}

fn compute_size_bar_metrics(
    current_bytes: usize,
    ref_lossless_bytes: Option<usize>,
    used_lossless: bool,
    scale_percent: u8,
    optimizing: bool,
) -> SizeBarMetrics {
    let cur_str = format_bytes(current_bytes);
    let suffix = if optimizing { "…" } else { "" };

    let Some(ref_bytes) = ref_lossless_bytes.filter(|&b| b > 0) else {
        let mode_lbl = if used_lossless { "lossless" } else { "WebP" };
        return SizeBarMetrics {
            top_ratio: 1.0,
            bot_ratio: 1.0,
            bot_bar_color: if used_lossless {
                COL_ACCENT
            } else {
                COL_TEXT_GREEN
            },
            bot_text_color: COL_TEXT_PRIMARY,
            top_label: "Lossless …".to_string(),
            bot_label: format!("{cur_str} ({mode_lbl}){suffix}"),
        };
    };

    let ref_str = format_bytes(ref_bytes);
    let max_b = ref_bytes.max(current_bytes).max(1) as f64;
    let top_ratio = (ref_bytes as f64 / max_b).clamp(0.02, 1.0);
    let bot_ratio = (current_bytes as f64 / max_b).clamp(0.02, 1.0);

    let pct_diff =
        (((current_bytes as f64 - ref_bytes as f64) / ref_bytes as f64) * 100.0).round() as i32;

    if used_lossless && scale_percent >= 100 {
        SizeBarMetrics {
            top_ratio,
            bot_ratio,
            bot_bar_color: COL_ACCENT,
            bot_text_color: COL_TEXT_BLUE,
            top_label: format!("Lossless {ref_str}"),
            bot_label: format!("{cur_str} (lossless){suffix}"),
        }
    } else if current_bytes > ref_bytes {
        let plus = pct_diff.abs().max(1);
        SizeBarMetrics {
            top_ratio,
            bot_ratio,
            bot_bar_color: COL_TEXT_AMBER,
            bot_text_color: COL_TEXT_AMBER,
            top_label: format!("Lossless {ref_str}"),
            bot_label: format!("{cur_str} (+{plus}%){suffix}"),
        }
    } else if current_bytes < ref_bytes {
        let saved = pct_diff.abs();
        let delta = if saved > 0 {
            format!("-{saved}%")
        } else {
            "0%".to_string()
        };
        SizeBarMetrics {
            top_ratio,
            bot_ratio,
            bot_bar_color: COL_TEXT_GREEN,
            bot_text_color: COL_TEXT_GREEN,
            top_label: format!("Lossless {ref_str}"),
            bot_label: format!("{cur_str} ({delta}){suffix}"),
        }
    } else {
        SizeBarMetrics {
            top_ratio,
            bot_ratio,
            bot_bar_color: COL_ACCENT,
            bot_text_color: COL_TEXT_PRIMARY,
            top_label: format!("Lossless {ref_str}"),
            bot_label: format!("{cur_str} (0%){suffix}"),
        }
    }
}

unsafe fn draw_size_bars(
    hdc: HDC,
    area: UiRect,
    state: &PreviewState,
    font_small: HFONT,
    font_small_bold: HFONT,
) {
    if area.width() <= 0 {
        return;
    }

    if let Some(ref err) = state.last_error {
        unsafe {
            SelectObject(hdc, font_small_bold as HGDIOBJ);
            draw_text_line(
                hdc,
                area,
                &format!("Encode error: {err}"),
                COL_TEXT_AMBER,
                DT_LEFT | DT_END_ELLIPSIS,
            );
        }
        return;
    }

    let Some(ref bytes) = state.encoded_bytes else {
        unsafe {
            SelectObject(hdc, font_small as HGDIOBJ);
            draw_text_line(hdc, area, "Encoding...", COL_TEXT_MUTED, DT_LEFT);
        }
        return;
    };

    let optimizing = state.encoded_seq != state.current_seq || !state.encoded_is_final;
    // Anchor top bar to 100%-scale lossless so scaling down (75%/50%/25%) visibly shrinks the green bar
    let ref_lossless = state.lossless_100_bytes.or(state.lossless_ref_bytes);
    let m = compute_size_bar_metrics(
        bytes.len(),
        ref_lossless,
        state.encoded_lossless,
        state.scale_percent,
        optimizing,
    );

    let pad_l = dip(4, state.dpi);
    let pad_r = dip(4, state.dpi);
    let label_gap = dip(10, state.dpi);
    let label_w = dip(112, state.dpi).min((area.width() / 2).max(dip(76, state.dpi)));

    let bar_x = area.left + pad_l;
    let label_x = (area.right - pad_r - label_w).max(bar_x);
    let bar_w = (label_x - label_gap - bar_x).max(0);

    let row_h = (area.height() / 2).max(dip(13, state.dpi));
    let top_row = UiRect::new(area.left, area.top, area.width(), row_h);
    let bot_row = UiRect::new(
        area.left,
        area.top + area.height() - row_h,
        area.width(),
        row_h,
    );

    let track_h = dip(7, state.dpi).max(4);
    let top_bar_y = top_row.top + (top_row.height() - track_h) / 2;
    let bot_bar_y = bot_row.top + (bot_row.height() - track_h) / 2;

    let min_fill = dip(6, state.dpi).min(bar_w);

    unsafe {
        if bar_w >= dip(24, state.dpi) {
            let top_track = UiRect::new(bar_x, top_bar_y, bar_w, track_h);
            let bot_track = UiRect::new(bar_x, bot_bar_y, bar_w, track_h);
            draw_rounded_box(hdc, top_track, track_h, COL_BAR_TRACK, COL_BAR_TRACK);
            draw_rounded_box(hdc, bot_track, track_h, COL_BAR_TRACK, COL_BAR_TRACK);

            let top_fill_w = ((bar_w as f64 * m.top_ratio).round() as i32)
                .clamp(min_fill, bar_w);
            let bot_fill_w = ((bar_w as f64 * m.bot_ratio).round() as i32)
                .clamp(min_fill, bar_w);

            let top_fill = UiRect::new(bar_x, top_bar_y, top_fill_w, track_h);
            let bot_fill = UiRect::new(bar_x, bot_bar_y, bot_fill_w, track_h);
            draw_rounded_box(hdc, top_fill, track_h, COL_LOSSLESS_RED, COL_LOSSLESS_RED);
            draw_rounded_box(hdc, bot_fill, track_h, m.bot_bar_color, m.bot_bar_color);
        }

        let top_lbl_rect = UiRect::new(label_x, top_row.top, label_w, top_row.height());
        let bot_lbl_rect = UiRect::new(label_x, bot_row.top, label_w, bot_row.height());

        SelectObject(hdc, font_small as HGDIOBJ);
        draw_text_line(
            hdc,
            top_lbl_rect,
            &m.top_label,
            COL_TEXT_MUTED,
            DT_RIGHT | DT_END_ELLIPSIS,
        );

        SelectObject(hdc, font_small_bold as HGDIOBJ);
        draw_text_line(
            hdc,
            bot_lbl_rect,
            &m.bot_label,
            m.bot_text_color,
            DT_RIGHT | DT_END_ELLIPSIS,
        );
    }
}

// ---------------------------------------------------------------------------
// Window Procedure & Completion Helpers
// ---------------------------------------------------------------------------

fn finish_and_close(cell: &RefCell<PreviewState>, outcome: PreviewOutcome) {
    let (hwnd, owner_hwnd, should_notify) = {
        let mut st = cell.borrow_mut();
        if !st.notified_owner {
            *st.outcome.lock().expect("outcome mutex poisoned") = Some(outcome);
            st.notified_owner = true;
            let notify = !st.suppress_notify.load(Ordering::Acquire);
            (st.hwnd, st.owner_hwnd, notify)
        } else {
            (st.hwnd, st.owner_hwnd, false)
        }
    };

    // Never hold RefCell borrow across PostMessageW / DestroyWindow!
    unsafe {
        if should_notify && !owner_hwnd.is_null() {
            let _ = PostMessageW(owner_hwnd, WM_APP_PREVIEW_COMPLETE, 0, 0);
        }
        if !hwnd.is_null() && IsWindow(hwnd) != 0 {
            let _ = DestroyWindow(hwnd);
        }
    }
}

fn trigger_accept(cell: &RefCell<PreviewState>) {
    let immediate = {
        let mut st = cell.borrow_mut();
        if st.can_accept_immediately() {
            st.build_accept_outcome()
        } else {
            st.accept_pending = true;
            // If user hit Enter while dragging or before a non-dragging job ran, ensure final pass runs
            if st.drag == DragMode::Slider {
                st.drag = DragMode::None;
                st.dispatch_encode(false, false);
            }
            None
        }
    };

    if let Some(outcome) = immediate {
        finish_and_close(cell, outcome);
    } else {
        let hwnd = cell.borrow().hwnd;
        unsafe {
            let _ = InvalidateRect(hwnd, std::ptr::null(), 0);
        }
    }
}

fn update_window_title(cell: &RefCell<PreviewState>) {
    let (hwnd, title) = {
        let st = cell.borrow();
        let (w, h) = st.current_scaled_dims();
        (st.hwnd, window_title(w, h, st.scale_percent))
    };
    let wide = to_wide(&title);
    unsafe {
        let _ = SetWindowTextW(hwnd, wide.as_ptr());
    }
}

fn loword_i32(l: LPARAM) -> i32 {
    (l as i16) as i32
}

fn hiword_i32(l: LPARAM) -> i32 {
    ((l >> 16) as i16) as i32
}

fn client_layout(hwnd: HWND, dpi: i32) -> Layout {
    let mut cr = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    unsafe {
        GetClientRect(hwnd, &mut cr);
    }
    compute_layout((cr.right - cr.left).max(1), (cr.bottom - cr.top).max(1), dpi)
}

unsafe extern "system" fn preview_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<PreviewState>;
        if ptr.is_null() {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }
        let cell = &*ptr;

        match msg {
            WM_ERASEBKGND => 1,
            WM_PAINT => {
                paint_preview(hwnd, &mut cell.borrow_mut());
                0
            }
            WM_GETMINMAXINFO => {
                let dpi = cell.borrow().dpi;
                let mut wr = RECT {
                    left: 0,
                    top: 0,
                    right: dip(MIN_CLIENT_W_DIP, dpi),
                    bottom: dip(MIN_CLIENT_H_DIP, dpi),
                };
                let _ = AdjustWindowRectExForDpi(&mut wr, WS_OVERLAPPEDWINDOW, 0, 0, dpi as u32);
                let mmi = &mut *(lparam as *mut MINMAXINFO);
                mmi.ptMinTrackSize.x = wr.right - wr.left;
                mmi.ptMinTrackSize.y = wr.bottom - wr.top;
                0
            }
            WM_DPICHANGED => {
                let new_dpi = (wparam & 0xFFFF) as i32;
                if new_dpi > 0 {
                    cell.borrow_mut().dpi = new_dpi;
                }
                if lparam != 0 {
                    let suggested = &*(lparam as *const RECT);
                    let _ = SetWindowPos(
                        hwnd,
                        std::ptr::null_mut(),
                        suggested.left,
                        suggested.top,
                        suggested.right - suggested.left,
                        suggested.bottom - suggested.top,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
                let _ = InvalidateRect(hwnd, std::ptr::null(), 0);
                0
            }
            WM_SIZE => {
                let _ = InvalidateRect(hwnd, std::ptr::null(), 0);
                0
            }
            WM_PREVIEW_UPDATE => {
                let maybe_accept = {
                    let mut st = cell.borrow_mut();
                    let mut accepted = None;
                    if let Some(upd) = st.worker.take_update()
                        && st.apply_update(upd)
                        && st.accept_pending
                        && st.can_accept_immediately()
                    {
                        accepted = st.build_accept_outcome();
                    }
                    accepted
                };
                if let Some(outcome) = maybe_accept {
                    finish_and_close(cell, outcome);
                } else {
                    let _ = InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                0
            }
            WM_SETCURSOR => {
                if (lparam & 0xFFFF) as u32 == 1 {
                    // HTCLIENT
                    let (hover, drag) = {
                        let st = cell.borrow();
                        (st.hover, st.drag)
                    };
                    let cursor_id = match (drag, hover) {
                        (DragMode::Pan { .. }, _) => IDC_SIZEALL,
                        (
                            _,
                            HitTarget::Slider
                            | HitTarget::LosslessBtn
                            | HitTarget::OriginalBtn
                            | HitTarget::ScaleBtn(_)
                            | HitTarget::CancelBtn
                            | HitTarget::AcceptBtn
                            | HitTarget::ZoomBadge,
                        ) => IDC_HAND,
                        _ => IDC_ARROW,
                    };
                    SetCursor(LoadCursorW(std::ptr::null_mut(), cursor_id));
                    return 1;
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_MOUSEMOVE => {
                let x = loword_i32(lparam);
                let y = hiword_i32(lparam);
                let (dpi, drag, need_track) = {
                    let mut st = cell.borrow_mut();
                    let track = !st.tracking_mouse;
                    st.tracking_mouse = true;
                    (st.dpi, st.drag, track)
                };
                if need_track {
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    let _ = TrackMouseEvent(&mut tme);
                }

                let layout = client_layout(hwnd, dpi);
                let mut repaint = false;

                match drag {
                    DragMode::Slider => {
                        let q = quality_from_slider_x(layout.slider_track, x);
                        let mut st = cell.borrow_mut();
                        if st.quality != q || st.lossless {
                            st.set_quality(q, true);
                            repaint = true;
                        }
                    }
                    DragMode::Pan {
                        start_x,
                        start_y,
                        orig_pan_x,
                        orig_pan_y,
                    } => {
                        let mut st = cell.borrow_mut();
                        st.pan_x = (orig_pan_x + (x - start_x)) as f64;
                        st.pan_y = (orig_pan_y + (y - start_y)) as f64;
                        repaint = true;
                    }
                    DragMode::OriginalHold | DragMode::None => {
                        let hit = hit_test(&layout, x, y);
                        let mut st = cell.borrow_mut();
                        if st.hover != hit {
                            st.hover = hit;
                            repaint = true;
                        }
                    }
                }

                if repaint {
                    let _ = InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                0
            }
            WM_MOUSELEAVE => {
                {
                    let mut st = cell.borrow_mut();
                    st.tracking_mouse = false;
                    st.hover = HitTarget::None;
                }
                let _ = InvalidateRect(hwnd, std::ptr::null(), 0);
                0
            }
            WM_LBUTTONDOWN => {
                let x = loword_i32(lparam);
                let y = hiword_i32(lparam);
                let dpi = cell.borrow().dpi;
                let layout = client_layout(hwnd, dpi);
                let hit = hit_test(&layout, x, y);

                let mut want_capture = false;
                let mut action_accept = false;
                let mut action_cancel = false;
                let mut title_changed = false;

                {
                    let mut st = cell.borrow_mut();
                    match hit {
                        HitTarget::Slider => {
                            let q = quality_from_slider_x(layout.slider_track, x);
                            st.drag = DragMode::Slider;
                            st.set_quality(q, true);
                            want_capture = true;
                        }
                        HitTarget::LosslessBtn => {
                            st.toggle_lossless();
                        }
                        HitTarget::OriginalBtn => {
                            st.drag = DragMode::OriginalHold;
                            st.show_original_btn = true;
                            want_capture = true;
                        }
                        HitTarget::ScaleBtn(pct) => {
                            if st.scale_percent != pct {
                                st.set_scale(pct);
                                title_changed = true;
                            }
                        }
                        HitTarget::ZoomBadge => {
                            st.toggle_zoom(layout.viewport);
                        }
                        HitTarget::Viewport => {
                            let (iw, ih) = st.current_scaled_dims();
                            let z = st.effective_zoom(layout.viewport, iw as i32, ih as i32);
                            if (iw as f64 * z) > layout.viewport.width() as f64
                                || (ih as f64 * z) > layout.viewport.height() as f64
                            {
                                st.drag = DragMode::Pan {
                                    start_x: x,
                                    start_y: y,
                                    orig_pan_x: st.pan_x.round() as i32,
                                    orig_pan_y: st.pan_y.round() as i32,
                                };
                                want_capture = true;
                            }
                        }
                        HitTarget::AcceptBtn => action_accept = true,
                        HitTarget::CancelBtn => action_cancel = true,
                        HitTarget::None => {}
                    }
                }

                if want_capture {
                    SetCapture(hwnd);
                }
                if title_changed {
                    update_window_title(cell);
                }
                if action_accept {
                    trigger_accept(cell);
                } else if action_cancel {
                    finish_and_close(cell, PreviewOutcome::Cancelled);
                } else {
                    let _ = InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                0
            }
            WM_LBUTTONUP => {
                let prev_drag = {
                    let mut st = cell.borrow_mut();
                    let d = st.drag;
                    st.drag = DragMode::None;
                    if d == DragMode::OriginalHold {
                        st.show_original_btn = false;
                    } else if d == DragMode::Slider {
                        // Kick off high-effort final pass now that slider drag ended
                        st.dispatch_encode(false, false);
                    }
                    d
                };
                if prev_drag != DragMode::None {
                    let _ = ReleaseCapture();
                    let _ = InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                0
            }
            WM_CAPTURECHANGED => {
                let changed = {
                    let mut st = cell.borrow_mut();
                    let prev = st.drag;
                    st.drag = DragMode::None;
                    st.show_original_btn = false;
                    if prev == DragMode::Slider {
                        st.dispatch_encode(false, false);
                    }
                    prev != DragMode::None
                };
                if changed {
                    let _ = InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                0
            }
            WM_LBUTTONDBLCLK => {
                let x = loword_i32(lparam);
                let y = hiword_i32(lparam);
                let dpi = cell.borrow().dpi;
                let layout = client_layout(hwnd, dpi);
                if layout.viewport.contains(x, y) && !layout.zoom_badge.contains(x, y) {
                    cell.borrow_mut().toggle_zoom(layout.viewport);
                    let _ = InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                0
            }
            WM_MOUSEWHEEL => {
                let delta = ((wparam >> 16) as i16) as i32;
                let steps = if delta > 0 { 1 } else if delta < 0 { -1 } else { 0 };
                if steps == 0 {
                    return 0;
                }
                let (hover, dpi) = {
                    let st = cell.borrow();
                    (st.hover, st.dpi)
                };
                let layout = client_layout(hwnd, dpi);
                let mut st = cell.borrow_mut();
                if hover == HitTarget::Slider {
                    let shift = GetKeyState(VK_SHIFT as i32) < 0;
                    let step = if shift { 5 } else { 2 };
                    let next_q = (st.quality as i32 + steps * step).clamp(1, 100) as u8;
                    st.set_quality(next_q, false);
                } else {
                    let (iw, ih) = st.current_scaled_dims();
                    let cur = st.effective_zoom(layout.viewport, iw as i32, ih as i32);
                    let factor = if steps > 0 { 1.25 } else { 0.8 };
                    let next = (cur * factor).clamp(0.1, 8.0);
                    st.zoom = ZoomMode::Custom(next);
                }
                drop(st);
                let _ = InvalidateRect(hwnd, std::ptr::null(), 0);
                0
            }
            WM_KEYDOWN => {
                let vk = wparam as u16;
                if vk == VK_ESCAPE {
                    finish_and_close(cell, PreviewOutcome::Cancelled);
                    return 0;
                }
                if vk == VK_RETURN {
                    trigger_accept(cell);
                    return 0;
                }
                if vk == VK_SPACE {
                    let mut st = cell.borrow_mut();
                    if !st.show_original_key {
                        st.show_original_key = true;
                        drop(st);
                        let _ = InvalidateRect(hwnd, std::ptr::null(), 0);
                    }
                    return 0;
                }
                if vk == VK_LEFT || vk == VK_RIGHT {
                    let shift = GetKeyState(VK_SHIFT as i32) < 0;
                    let step = if shift { 5 } else { 1 };
                    let dir = if vk == VK_RIGHT { 1 } else { -1 };
                    {
                        let mut st = cell.borrow_mut();
                        let next_q = (st.quality as i32 + dir * step).clamp(1, 100) as u8;
                        st.set_quality(next_q, false);
                    }
                    let _ = InvalidateRect(hwnd, std::ptr::null(), 0);
                    return 0;
                }
                let dpi = cell.borrow().dpi;
                let layout = client_layout(hwnd, dpi);
                let mut title_changed = false;
                let mut repaint = false;
                {
                    let mut st = cell.borrow_mut();
                    match vk {
                        0x4C => {
                            // 'L' -> toggle Lossless
                            st.toggle_lossless();
                            repaint = true;
                        }
                        0x5A => {
                            // 'Z' -> toggle Fit / 1:1 zoom
                            st.toggle_zoom(layout.viewport);
                            repaint = true;
                        }
                        0x31 => {
                            // '1' -> 100%
                            if st.scale_percent != 100 {
                                st.set_scale(100);
                                title_changed = true;
                                repaint = true;
                            }
                        }
                        0x32 => {
                            // '2' -> 75%
                            if st.scale_percent != 75 {
                                st.set_scale(75);
                                title_changed = true;
                                repaint = true;
                            }
                        }
                        0x33 => {
                            // '3' -> 50%
                            if st.scale_percent != 50 {
                                st.set_scale(50);
                                title_changed = true;
                                repaint = true;
                            }
                        }
                        0x34 => {
                            // '4' -> 25%
                            if st.scale_percent != 25 {
                                st.set_scale(25);
                                title_changed = true;
                                repaint = true;
                            }
                        }
                        _ => {}
                    }
                }
                if title_changed {
                    update_window_title(cell);
                }
                if repaint {
                    let _ = InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                0
            }
            WM_KEYUP => {
                if wparam as u16 == VK_SPACE {
                    let mut st = cell.borrow_mut();
                    if st.show_original_key {
                        st.show_original_key = false;
                        drop(st);
                        let _ = InvalidateRect(hwnd, std::ptr::null(), 0);
                    }
                }
                0
            }
            WM_KILLFOCUS => {
                let mut st = cell.borrow_mut();
                if st.show_original_key {
                    st.show_original_key = false;
                    drop(st);
                    let _ = InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                0
            }
            WM_CLOSE => {
                finish_and_close(cell, PreviewOutcome::Cancelled);
                0
            }
            WM_NCDESTROY => {
                // Reclaim PreviewState, join worker thread cleanly before window memory is freed
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                let owned_cell = Box::from_raw(ptr as *mut RefCell<PreviewState>);
                let mut owned = owned_cell.into_inner();
                owned.worker.shutdown();
                drop(owned);
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_byte_sizes_cleanly() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1024), "1.0 KB");
        assert_eq!(format_bytes(38_400), "37.5 KB");
        assert_eq!(format_bytes(150 * 1024), "150 KB");
        assert_eq!(format_bytes(2 * 1024 * 1024), "2.00 MB");
    }

    #[test]
    fn slider_mapping_round_trips_endpoints_and_midpoint() {
        let track = UiRect::new(100, 10, 198, 6);
        assert_eq!(quality_from_slider_x(track, 0), 1);
        assert_eq!(quality_from_slider_x(track, 100), 1);
        assert_eq!(quality_from_slider_x(track, 199), 51);
        assert_eq!(quality_from_slider_x(track, 298), 100);
        assert_eq!(quality_from_slider_x(track, 999), 100);

        assert_eq!(slider_thumb_x(track, 1), 100);
        assert_eq!(slider_thumb_x(track, 100), 298);
    }

    #[test]
    fn layout_controls_do_not_overlap_at_minimum_size() {
        for dpi in [96, 120, 144, 192] {
            let cw = dip(MIN_CLIENT_W_DIP, dpi);
            let ch = dip(MIN_CLIENT_H_DIP, dpi);
            let l = compute_layout(cw, ch, dpi);

            assert!(l.slider_track.width() >= 20);
            assert!(l.quality_label.right <= l.slider_hit.left);
            assert!(l.slider_hit.right <= l.quality_value.left);
            assert!(l.quality_value.right <= l.lossless_btn.left);
            assert!(l.lossless_btn.right <= l.original_btn.left);
            assert!(l.original_btn.right <= cw);

            let last_scale = l.scale_btns[3].1;
            assert!(last_scale.right <= l.stats_rect.left);
            assert!(l.stats_rect.width() >= dip(200, dpi));
            assert!(l.stats_rect.right <= l.cancel_btn.left);
            assert!(l.cancel_btn.right <= l.accept_btn.left);
            assert!(l.accept_btn.right <= cw);
        }
    }

    #[test]
    fn size_bar_metrics_cover_smaller_lossless_and_bigger_states() {
        // Smaller lossy -> green bar, top=1.0, bot<1.0
        let smaller = compute_size_bar_metrics(50 * 1024, Some(200 * 1024), false, 100, false);
        assert_eq!(smaller.top_ratio, 1.0);
        assert!((smaller.bot_ratio - 0.25).abs() < 1e-6);
        assert_eq!(smaller.bot_bar_color, COL_TEXT_GREEN);
        assert_eq!(smaller.top_label, "Lossless 200 KB");
        assert_eq!(smaller.bot_label, "50.0 KB (-75%)");

        // Lossless at 100% -> blue bar, equal ratios
        let ll100 = compute_size_bar_metrics(28_672, Some(28_672), true, 100, false);
        assert_eq!(ll100.top_ratio, 1.0);
        assert_eq!(ll100.bot_ratio, 1.0);
        assert_eq!(ll100.bot_bar_color, COL_ACCENT);
        assert_eq!(ll100.bot_label, "28.0 KB (lossless)");

        // Scaled-down lossless (50%) vs 100% lossless baseline -> green bar shrinks visually
        let ll50 = compute_size_bar_metrics(60 * 1024, Some(200 * 1024), true, 50, false);
        assert_eq!(ll50.top_ratio, 1.0);
        assert!((ll50.bot_ratio - 0.30).abs() < 1e-6);
        assert_eq!(ll50.bot_bar_color, COL_TEXT_GREEN);
        assert_eq!(ll50.bot_label, "60.0 KB (-70%)");

        // Lossy larger than lossless -> amber warning, top bar shrinks relative to bigger bottom bar
        let bigger = compute_size_bar_metrics(150 * 1024, Some(100 * 1024), false, 100, true);
        assert_eq!(bigger.bot_ratio, 1.0);
        assert!((bigger.top_ratio - (100.0 / 150.0)).abs() < 1e-6);
        assert_eq!(bigger.bot_bar_color, COL_TEXT_AMBER);
        assert_eq!(bigger.bot_label, "150 KB (+50%)…");
    }
}
