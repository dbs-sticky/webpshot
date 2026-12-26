#![windows_subsystem = "windows"]

mod capture;
mod clipboard;
mod config;
mod hotkey;
mod preview;
mod startup;
mod tray;
mod util;
mod webp_enc;
mod worker;

use clipboard::{ClipboardReadTry, PublishTry};
use config::{APP_NAME, Config, LoadOutcome, ReloadOutcome};
use hotkey::{ActiveHotkeys, HOTKEY_ID_CAPTURE, HOTKEY_ID_CLIPBOARD, Win32Hotkeys};
use preview::{
    PreviewConfig, PreviewOutcome, PreviewResult, PreviewSession, WM_APP_PREVIEW_COMPLETE,
};
use std::cell::RefCell;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant, SystemTime};
use tray::{
    IDM_AUTO_CONVERT, IDM_CAPTURE, IDM_CAPTURE_DELAYED, IDM_CONVERT_CLIP, IDM_EDIT_CONFIG,
    IDM_OPEN_TEMP, IDM_PREVIEW_CAPTURE, IDM_QUIT, IDM_RELOAD_CONFIG, IDM_STARTUP, NIN_KEYSELECT,
    NIN_SELECT, TRAY_FAST_ATTEMPTS, TRAY_MAX_ATTEMPTS, TrayHandle, TrayOwner, TrayRetryState,
    TrayTimerDirective, WM_APP_TRAY,
};
use util::{open_path, staging_dir, to_wide};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, SYSTEMTIME,
    WPARAM,
};
use windows_sys::Win32::System::DataExchange::{
    AddClipboardFormatListener, RemoveClipboardFormatListener,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Recovery::RegisterApplicationRestart;
use windows_sys::Win32::System::SystemInformation::GetLocalTime;
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, FindWindowW, GWLP_USERDATA,
    GetMessageW, GetWindowLongPtrW, KillTimer, MSG, PostMessageW, PostQuitMessage, RegisterClassW,
    RegisterWindowMessageW, SetTimer, SetWindowLongPtrW, TranslateMessage, WM_APP, WM_CANCELMODE,
    WM_CLIPBOARDUPDATE, WM_CLOSE, WM_CONTEXTMENU, WM_DESTROY, WM_ENDSESSION, WM_HOTKEY,
    WM_QUERYENDSESSION, WM_SETTINGCHANGE, WM_TIMER, WNDCLASSW, WS_EX_TOOLWINDOW, WS_POPUP,
};
use worker::{
    FreshnessGate, JobId, JobInput, JobOutcome, JobRequest, JobSource, JobWorker, ReadyToPublish,
};

const OWNER_CLASS: &str = "WebPShotOwnerWindow";
const MUTEX_NAME: &str = "Local\\WebPShotSingleton";
const RESTART_ARG: &str = "--restarted";
const WM_APP_JOB_READY: u32 = WM_APP + 2;
const WM_APP_WAKE: u32 = WM_APP + 3;

const TIMER_AUTO_CLIP: usize = 1;
const TIMER_TRAY_RETRY: usize = 2;
const TIMER_DELAYED_CAPTURE: usize = 3;
const TIMER_CLIP_READ_RETRY: usize = 4;
const TIMER_CLIP_WRITE_RETRY: usize = 5;

const DELAYED_CAPTURE_MS: u32 = 5000;
const CLIP_RETRY_INTERVAL_MS: u32 = 35;
const CLIP_RETRY_BUDGET: Duration = Duration::from_millis(700);
const STAGING_KEEP_COUNT: usize = 20;

static TASKBAR_CREATED_MSG: AtomicU32 = AtomicU32::new(0);

struct PendingClipboardRead {
    source: JobSource,
    allow_file_drop: bool,
    min_stage: u8,
    expected_seq: Option<u32>,
    fallback_job: Option<(JobId, u64)>,
    fallback_error: Option<String>,
    deadline: Instant,
}

struct PendingClipboardWrite {
    ready: ReadyToPublish,
    deadline: Instant,
}

struct AppState {
    hinstance: HINSTANCE,
    hwnd: HWND,
    cfg: Config,
    cfg_mtime: Option<SystemTime>,
    last_invalid_cfg_mtime: Option<SystemTime>,
    active_hotkeys: ActiveHotkeys,
    tray_handle: TrayHandle,
    tray_retry: TrayRetryState,
    capturing: bool,
    menu_open: bool,
    deferred_capture: bool,
    clip_listener_active: bool,
    last_self_clip_seq: u32,
    last_seen_clip_seq: u32,
    pending_read: Option<PendingClipboardRead>,
    pending_write: Option<PendingClipboardWrite>,
    preview_session: Option<PreviewSession>,
    worker: JobWorker,
}

impl AppState {
    fn display_config(&self) -> Config {
        let mut c = self.cfg.clone();
        let effective = self.active_hotkeys.effective_specs();
        c.hotkey = effective.capture;
        c.clipboard_hotkey = effective.clipboard;
        c
    }
}

/// Sync the Windows clipboard format listener outside of any `RefCell` borrow.
/// Returns `Err` if enabling the listener failed so callers can keep state consistent.
fn sync_clipboard_listener(cell: &RefCell<AppState>, want: bool) -> Result<(), String> {
    let (hwnd, active) = {
        let state = cell.borrow();
        (state.hwnd, state.clip_listener_active)
    };

    if want && !active {
        let seq = clipboard::sequence_number();
        // SAFETY: `hwnd` is a live top-level owner window created on this thread.
        let ok = unsafe { AddClipboardFormatListener(hwnd) != 0 };
        if ok {
            let mut state = cell.borrow_mut();
            state.last_seen_clip_seq = seq;
            state.clip_listener_active = true;
            Ok(())
        } else {
            Err("Windows AddClipboardFormatListener failed".to_string())
        }
    } else if !want && active {
        // SAFETY: Removing listener and cancelling pending auto-debounce timer on this thread.
        unsafe {
            let _ = KillTimer(hwnd, TIMER_AUTO_CLIP);
            let _ = RemoveClipboardFormatListener(hwnd);
        }
        cell.borrow_mut().clip_listener_active = false;
        Ok(())
    } else {
        Ok(())
    }
}

/// Apply hotkeys atomically outside any `RefCell` borrow (R10).
fn apply_hotkeys_from_specs(
    cell: &RefCell<AppState>,
    capture_spec: &str,
    clipboard_spec: &str,
    notify_on_error: bool,
) -> Result<(), String> {
    let (hwnd, tray, mut active_copy) = {
        let state = cell.borrow();
        (state.hwnd, state.tray_handle, state.active_hotkeys.clone())
    };

    let mut backend = Win32Hotkeys::new(hwnd);
    let res = hotkey::apply_hotkeys(&mut backend, &mut active_copy, capture_spec, clipboard_spec);

    {
        let mut state = cell.borrow_mut();
        state.active_hotkeys = active_copy;
    }

    if let Err(ref e) = res
        && notify_on_error
    {
        tray.notify(
            APP_NAME,
            &format!("{e} Edit config.toml to fix hotkeys."),
            false,
        );
    }
    res
}

/// Invalidate any outstanding automatic clipboard work when auto-convert is disabled (R1).
fn invalidate_auto_work(cell: &RefCell<AppState>) {
    let hwnd = {
        let mut state = cell.borrow_mut();
        state.worker.gate().invalidate_auto_jobs();
        state.worker.drop_pending_auto_jobs();

        if state
            .pending_read
            .as_ref()
            .is_some_and(|r| r.source == JobSource::ClipboardAuto)
        {
            state.pending_read = None;
        }
        if state
            .pending_write
            .as_ref()
            .is_some_and(|w| w.ready.source == JobSource::ClipboardAuto)
        {
            // Dropping PendingClipboardWrite cleans up its unpublished StagedFile
            state.pending_write = None;
        }
        state.hwnd
    };
    unsafe {
        let _ = KillTimer(hwnd, TIMER_AUTO_CLIP);
    }
}

/// Reload config if changed on disk (or forced), retaining last valid config on errors (R9, R10, R11).
fn reload_config(cell: &RefCell<AppState>, force: bool) {
    let (last_mtime, last_invalid_mtime, tray) = {
        let state = cell.borrow();
        (
            state.cfg_mtime,
            state.last_invalid_cfg_mtime,
            state.tray_handle,
        )
    };

    let path = Config::config_path();
    match Config::reload_from(&path, last_mtime, force) {
        ReloadOutcome::Unchanged => {}
        ReloadOutcome::Failed { mtime, error } => {
            let should_notify = force || mtime != last_invalid_mtime;
            cell.borrow_mut().last_invalid_cfg_mtime = mtime;
            if should_notify {
                tray.notify(
                    APP_NAME,
                    &format!("Settings not reloaded (keeping previous): {error}"),
                    false,
                );
            }
        }
        ReloadOutcome::Reloaded {
            config: mut new_cfg,
            mtime,
        } => {
            let old_auto = cell.borrow().cfg.auto_convert_clipboard;

            let hk_res =
                apply_hotkeys_from_specs(cell, &new_cfg.hotkey, &new_cfg.clipboard_hotkey, true);
            if hk_res.is_err() {
                // Keep displayed hotkeys consistent with what is actually registered
                let effective = cell.borrow().active_hotkeys.effective_specs();
                new_cfg.hotkey = effective.capture;
                new_cfg.clipboard_hotkey = effective.clipboard;
            }

            let listener_res = sync_clipboard_listener(cell, new_cfg.auto_convert_clipboard);
            if let Err(ref e) = listener_res {
                new_cfg.auto_convert_clipboard = old_auto;
                tray.notify(
                    APP_NAME,
                    &format!("Could not enable auto-convert clipboard listener: {e}"),
                    false,
                );
            } else if old_auto && !new_cfg.auto_convert_clipboard {
                invalidate_auto_work(cell);
            }

            let display_cfg = {
                let mut state = cell.borrow_mut();
                state.cfg = new_cfg;
                state.cfg_mtime = mtime;
                state.last_invalid_cfg_mtime = None;
                state.display_config()
            };
            tray.refresh(&display_cfg);

            if force && hk_res.is_ok() && listener_res.is_ok() {
                tray.notify(APP_NAME, "Settings reloaded.", false);
            }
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

fn cancel_pending_read(cell: &RefCell<AppState>) {
    let hwnd = {
        let mut state = cell.borrow_mut();
        state.pending_read = None;
        state.hwnd
    };
    unsafe {
        let _ = KillTimer(hwnd, TIMER_CLIP_READ_RETRY);
    }
}

fn cancel_pending_write(cell: &RefCell<AppState>) {
    let hwnd = {
        let mut state = cell.borrow_mut();
        state.pending_write = None;
        state.hwnd
    };
    unsafe {
        let _ = KillTimer(hwnd, TIMER_CLIP_WRITE_RETRY);
    }
}

/// Close any open preview window outside any `RefCell` borrow.
fn close_preview(cell: &RefCell<AppState>) {
    let old = cell.borrow_mut().preview_session.take();
    drop(old);
}

fn open_preview(cell: &RefCell<AppState>, source: JobSource, image: webp_enc::ImageData) {
    close_preview(cell);
    cancel_pending_write(cell);

    let (hinstance, hwnd, tray, preview_cfg) = {
        let state = cell.borrow();
        (
            state.hinstance,
            state.hwnd,
            state.tray_handle,
            PreviewConfig {
                initial_quality: state.cfg.lossy_quality,
                fast_effort: state.cfg.webp_effort,
                final_effort: state.cfg.final_webp_effort,
            },
        )
    };

    // Never hold `AppState` borrow while creating/showing a Win32 window
    match PreviewSession::open(hinstance, hwnd, source, image, preview_cfg) {
        Ok(session) => {
            cell.borrow_mut().preview_session = Some(session);
        }
        Err(e) => {
            tray.notify(APP_NAME, &format!("Could not open preview: {e}"), false);
        }
    }
}

fn publish_preview_result(cell: &RefCell<AppState>, res: PreviewResult) {
    let tray = cell.borrow().tray_handle;
    let (staged_file, hdrop_payload) =
        match worker::stage_encoded_webp(&res.bytes, &staging_dir(), STAGING_KEEP_COUNT) {
            Ok(pair) => pair,
            Err(e) => {
                tray.notify(APP_NAME, &e, false);
                return;
            }
        };

    // User explicitly accepted right now: issue a fresh job ID and current clipboard sequence
    let (id, auto_gen) = cell.borrow().worker.gate().accept_job();
    let expected_seq = clipboard::sequence_number();
    let ready = ReadyToPublish {
        id,
        source: res.source,
        auto_gen,
        expected_seq,
        staged_file,
        hdrop_payload,
        byte_len: res.bytes.len(),
        used_lossless: res.used_lossless,
    };
    let pending = PendingClipboardWrite {
        ready,
        deadline: Instant::now() + CLIP_RETRY_BUDGET,
    };
    attempt_clipboard_write(cell, pending);
}

fn handle_preview_complete(cell: &RefCell<AppState>) {
    let session = cell.borrow_mut().preview_session.take();
    let outcome = session.as_ref().and_then(PreviewSession::take_outcome);
    drop(session);

    if let Some(PreviewOutcome::Accepted(res)) = outcome {
        publish_preview_result(cell, res);
    }
}

fn submit_job(
    cell: &RefCell<AppState>,
    source: JobSource,
    expected_seq: u32,
    input: JobInput,
    existing_job: Option<(JobId, u64)>,
) {
    // Superseding any older pending clipboard write immediately releases its unpublished StagedFile
    cancel_pending_write(cell);

    let state = cell.borrow();
    let (id, auto_gen) = match existing_job {
        Some((id, ag)) => {
            if !state.worker.gate().is_job_eligible(id, source, ag) {
                return;
            }
            (id, ag)
        }
        None => state.worker.gate().accept_job(),
    };

    let req = JobRequest {
        id,
        source,
        auto_gen,
        expected_seq,
        input,
        lossy_quality: state.cfg.lossy_quality,
        webp_effort: state.cfg.webp_effort,
        preview: state.cfg.preview_after_capture && matches!(source, JobSource::ClipboardManual),
        staging_dir: staging_dir(),
        keep_count: STAGING_KEEP_COUNT,
    };
    let _ = state.worker.submit(req);
}

fn run_capture(cell: &RefCell<AppState>) {
    let (hwnd, defer_until_menu_closes) = {
        let mut state = cell.borrow_mut();
        if state.capturing {
            return;
        }
        if state.menu_open {
            // Avoid stacking the capture modal loop on top of an open TrackPopupMenuEx (which
            // would also capture the menu into the screenshot); dismiss the menu and run right after.
            state.deferred_capture = true;
            (state.hwnd, true)
        } else {
            (state.hwnd, false)
        }
    };
    if defer_until_menu_closes {
        unsafe {
            let _ = PostMessageW(hwnd, WM_CANCELMODE, 0, 0);
        }
        return;
    }
    unsafe {
        let _ = KillTimer(hwnd, TIMER_DELAYED_CAPTURE);
    }
    reload_config(cell, false);
    // Close any open preview window before capturing so it won't appear in the screenshot
    close_preview(cell);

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
        Ok(Some(selection)) => {
            cancel_pending_read(cell);
            let show_preview = cell.borrow().cfg.preview_after_capture;
            if show_preview {
                open_preview(cell, JobSource::ScreenCapture, selection.image);
            } else {
                submit_job(
                    cell,
                    JobSource::ScreenCapture,
                    selection.clipboard_seq,
                    JobInput::Image(selection.image),
                    None,
                );
            }
        }
        Ok(None) => {
            // Cancelled capture must never publish or disrupt existing clipboard
        }
        Err(e) => {
            tray.notify(APP_NAME, &format!("Capture failed: {e}"), false);
        }
    }
}

fn start_clipboard_read(
    cell: &RefCell<AppState>,
    source: JobSource,
    min_stage: u8,
    expected_seq: Option<u32>,
    fallback_job: Option<(JobId, u64)>,
    fallback_error: Option<String>,
) {
    if cell.borrow().capturing {
        return;
    }
    if matches!(source, JobSource::ClipboardManual) && fallback_job.is_none() {
        reload_config(cell, false);
    }

    let pending = PendingClipboardRead {
        source,
        allow_file_drop: matches!(source, JobSource::ClipboardManual),
        min_stage,
        expected_seq,
        fallback_job,
        fallback_error,
        deadline: Instant::now() + CLIP_RETRY_BUDGET,
    };
    attempt_clipboard_read(cell, pending);
}

fn attempt_clipboard_read(cell: &RefCell<AppState>, pending: PendingClipboardRead) {
    let (hwnd, tray, still_valid) = {
        let state = cell.borrow();
        let ok = if state.capturing {
            false
        } else if let Some((id, ag)) = pending.fallback_job {
            state.worker.gate().is_job_eligible(id, pending.source, ag)
        } else if pending.source == JobSource::ClipboardAuto {
            state.cfg.auto_convert_clipboard
        } else {
            true
        };
        (state.hwnd, state.tray_handle, ok)
    };

    if !still_valid {
        cancel_pending_read(cell);
        return;
    }

    // Single non-blocking OpenClipboard attempt (R2)
    match clipboard::try_snapshot_clipboard(
        hwnd,
        pending.allow_file_drop,
        pending.min_stage,
        pending.expected_seq,
    ) {
        ClipboardReadTry::Ready(snapshot) => {
            cancel_pending_read(cell);
            submit_job(
                cell,
                pending.source,
                snapshot.sequence,
                JobInput::ClipboardRaw {
                    payload: snapshot.payload,
                    stage: snapshot.stage,
                },
                pending.fallback_job,
            );
        }
        ClipboardReadTry::Busy => {
            if Instant::now() < pending.deadline {
                cell.borrow_mut().pending_read = Some(pending);
                unsafe {
                    SetTimer(hwnd, TIMER_CLIP_READ_RETRY, CLIP_RETRY_INTERVAL_MS, None);
                }
            } else {
                cancel_pending_read(cell);
                if matches!(pending.source, JobSource::ClipboardManual) {
                    tray.notify(APP_NAME, "Clipboard read failed: Clipboard is busy", false);
                }
            }
        }
        ClipboardReadTry::Empty => {
            cancel_pending_read(cell);
            if matches!(pending.source, JobSource::ClipboardManual) {
                if let Some(err) = pending.fallback_error {
                    tray.notify(
                        APP_NAME,
                        &format!("Clipboard image could not be decoded: {err}"),
                        false,
                    );
                } else if pending.fallback_job.is_none() {
                    maybe_notify(cell, "No image on clipboard to convert.");
                }
            }
        }
        ClipboardReadTry::Stale => {
            cancel_pending_read(cell);
        }
        ClipboardReadTry::Error(e) => {
            cancel_pending_read(cell);
            if matches!(pending.source, JobSource::ClipboardManual) {
                tray.notify(APP_NAME, &format!("Clipboard read failed: {e}"), false);
            }
        }
    }
}

fn handle_completed_job(cell: &RefCell<AppState>) {
    let outcome = cell.borrow().worker.take_completed();
    let Some(outcome) = outcome else {
        return;
    };

    match outcome {
        JobOutcome::Ready(ready) => {
            let pending = PendingClipboardWrite {
                ready,
                deadline: Instant::now() + CLIP_RETRY_BUDGET,
            };
            attempt_clipboard_write(cell, pending);
        }
        JobOutcome::ReadyForPreview {
            id,
            source,
            auto_gen,
            expected_seq,
            image,
        } => {
            let fresh = {
                let state = cell.borrow();
                state.worker.gate().is_fresh(
                    id,
                    source,
                    auto_gen,
                    expected_seq,
                    clipboard::sequence_number(),
                )
            };
            if fresh {
                open_preview(cell, source, image);
            }
        }
        JobOutcome::NeedsClipboardFallback {
            id,
            source,
            auto_gen,
            expected_seq,
            next_stage,
            prior_error,
        } => {
            let fresh = {
                let state = cell.borrow();
                state.worker.gate().is_fresh(
                    id,
                    source,
                    auto_gen,
                    expected_seq,
                    clipboard::sequence_number(),
                )
            };
            if fresh {
                start_clipboard_read(
                    cell,
                    source,
                    next_stage,
                    Some(expected_seq),
                    Some((id, auto_gen)),
                    Some(prior_error),
                );
            }
        }
        JobOutcome::Empty {
            id,
            source,
            auto_gen,
        } => {
            let current = {
                let state = cell.borrow();
                state.worker.gate().is_job_eligible(id, source, auto_gen)
            };
            if current && matches!(source, JobSource::ClipboardManual) {
                maybe_notify(cell, "No image on clipboard to convert.");
            }
        }
        JobOutcome::Stale => {}
        JobOutcome::Error {
            id,
            source,
            auto_gen,
            message,
        } => {
            let (tray, show) = {
                let state = cell.borrow();
                let eligible = state.worker.gate().is_job_eligible(id, source, auto_gen);
                (
                    state.tray_handle,
                    eligible && !matches!(source, JobSource::ClipboardAuto),
                )
            };
            if show {
                tray.notify(APP_NAME, &message, false);
            }
        }
    }
}

fn attempt_clipboard_write(cell: &RefCell<AppState>, mut pending: PendingClipboardWrite) {
    let (hwnd, tray, cfg, pre_fresh) = {
        let state = cell.borrow();
        let fresh = state.worker.gate().is_fresh(
            pending.ready.id,
            pending.ready.source,
            pending.ready.auto_gen,
            pending.ready.expected_seq,
            clipboard::sequence_number(),
        );
        (state.hwnd, state.tray_handle, state.cfg.clone(), fresh)
    };

    if !pre_fresh {
        // Stale before opening clipboard -> drop `pending` (deletes unpublished StagedFile), no toast
        cancel_pending_write(cell);
        drop(pending);
        return;
    }

    let id = pending.ready.id;
    let source = pending.ready.source;
    let auto_gen = pending.ready.auto_gen;
    let expected_seq = pending.ready.expected_seq;

    let res = clipboard::try_publish_hdrop_if_fresh(
        hwnd,
        &pending.ready.hdrop_payload,
        expected_seq,
        || {
            cell.borrow()
                .worker
                .gate()
                .is_job_eligible(id, source, auto_gen)
        },
    );

    match res {
        PublishTry::Published(new_seq) => {
            pending.ready.staged_file.mark_published();
            cancel_pending_write(cell);
            {
                let mut state = cell.borrow_mut();
                state.last_self_clip_seq = new_seq;
                state.last_seen_clip_seq = new_seq;
            }
            let size_str = preview::format_bytes(pending.ready.byte_len);
            let codec = if pending.ready.used_lossless {
                "lossless"
            } else {
                "lossy"
            };
            let prefix = match source {
                JobSource::ClipboardAuto => "Auto-converted — ",
                JobSource::ClipboardManual => "Converted — ",
                JobSource::ScreenCapture => "",
            };
            if cfg.notifications {
                tray.notify(
                    APP_NAME,
                    &format!("{prefix}WebP ready to paste ({size_str}, {codec})"),
                    cfg.notification_sound,
                );
            }
        }
        PublishTry::Stale => {
            cancel_pending_write(cell);
            drop(pending);
        }
        PublishTry::Busy => {
            if Instant::now() < pending.deadline {
                cell.borrow_mut().pending_write = Some(pending);
                unsafe {
                    SetTimer(hwnd, TIMER_CLIP_WRITE_RETRY, CLIP_RETRY_INTERVAL_MS, None);
                }
            } else {
                cancel_pending_write(cell);
                drop(pending);
                if !matches!(source, JobSource::ClipboardAuto) {
                    tray.notify(APP_NAME, "Encoded WebP, but clipboard stayed busy.", false);
                }
            }
        }
        PublishTry::Error(e) => {
            cancel_pending_write(cell);
            drop(pending);
            if !matches!(source, JobSource::ClipboardAuto) {
                tray.notify(
                    APP_NAME,
                    &format!("Encoded WebP, but clipboard failed: {e}"),
                    false,
                );
            }
        }
    }
}

fn toggle_preview_capture(cell: &RefCell<AppState>) {
    let target = !cell.borrow().cfg.preview_after_capture;
    reload_config(cell, false);

    let (tray, old_cfg) = {
        let state = cell.borrow();
        (state.tray_handle, state.cfg.clone())
    };

    let mut new_cfg = old_cfg;
    new_cfg.preview_after_capture = target;

    match new_cfg.save_preserving_invalid_file() {
        Ok(mtime) => {
            let display_cfg = {
                let mut state = cell.borrow_mut();
                state.cfg = new_cfg.clone();
                state.cfg_mtime = mtime;
                state.last_invalid_cfg_mtime = None;
                state.display_config()
            };
            tray.refresh(&display_cfg);

            let state_str = if target { "enabled" } else { "disabled" };
            if new_cfg.notifications {
                tray.notify(
                    APP_NAME,
                    &format!("Preview before copying {state_str}."),
                    new_cfg.notification_sound,
                );
            }
        }
        Err(e) => {
            tray.notify(
                APP_NAME,
                &format!("Could not save preview toggle: {e}"),
                false,
            );
        }
    }
}

fn toggle_auto_convert(cell: &RefCell<AppState>) {
    // Capture the user's intended toggle state before refreshing from disk so concurrent edits
    // to other fields (e.g. quality/hotkeys) made while the menu was open are preserved.
    let target = !cell.borrow().cfg.auto_convert_clipboard;
    reload_config(cell, false);

    let (tray, old_cfg) = {
        let state = cell.borrow();
        (state.tray_handle, state.cfg.clone())
    };

    let mut new_cfg = old_cfg.clone();
    new_cfg.auto_convert_clipboard = target;

    // R11 + R9: First verify we can persist without clobbering invalid TOML, and activate listener
    if target && let Err(e) = sync_clipboard_listener(cell, true) {
        tray.notify(
            APP_NAME,
            &format!("Could not enable auto-convert clipboard images: {e}"),
            false,
        );
        return;
    }

    match new_cfg.save_preserving_invalid_file() {
        Ok(mtime) => {
            if !target {
                let _ = sync_clipboard_listener(cell, false);
                invalidate_auto_work(cell);
            }
            let display_cfg = {
                let mut state = cell.borrow_mut();
                state.cfg = new_cfg.clone();
                state.cfg_mtime = mtime;
                state.last_invalid_cfg_mtime = None;
                state.display_config()
            };
            tray.refresh(&display_cfg);

            let state_str = if target {
                "enabled (copied images will convert to WebP automatically)"
            } else {
                "disabled"
            };
            if new_cfg.notifications {
                tray.notify(
                    APP_NAME,
                    &format!("Auto-convert clipboard images {state_str}."),
                    new_cfg.notification_sound,
                );
            }
        }
        Err(e) => {
            // Roll back listener if we had just enabled it
            if target {
                let _ = sync_clipboard_listener(cell, false);
            }
            tray.notify(
                APP_NAME,
                &format!("Could not save auto-convert toggle: {e}"),
                false,
            );
        }
    }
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
        IDM_CONVERT_CLIP => {
            start_clipboard_read(cell, JobSource::ClipboardManual, 0, None, None, None)
        }
        IDM_PREVIEW_CAPTURE => toggle_preview_capture(cell),
        IDM_AUTO_CONVERT => toggle_auto_convert(cell),
        IDM_STARTUP => {
            let tray = cell.borrow().tray_handle;
            let target = !startup::is_enabled();
            match startup::set_enabled(target) {
                Ok(()) => {
                    let msg = if target {
                        "Start with Windows enabled."
                    } else {
                        "Start with Windows disabled."
                    };
                    maybe_notify(cell, msg);
                }
                Err(e) => {
                    tray.notify(APP_NAME, &format!("Startup toggle failed: {e}"), false);
                }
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
                let (cfg, tray) = {
                    let state = cell.borrow();
                    (state.cfg.clone(), state.tray_handle)
                };
                match cfg.save_to(&cfg_path) {
                    Ok(mtime) => cell.borrow_mut().cfg_mtime = mtime,
                    Err(e) => {
                        tray.notify(
                            APP_NAME,
                            &format!("Could not create config.toml: {e}"),
                            false,
                        );
                        return;
                    }
                }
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

fn kill_all_timers(hwnd: HWND) {
    unsafe {
        for id in [
            TIMER_AUTO_CLIP,
            TIMER_TRAY_RETRY,
            TIMER_DELAYED_CAPTURE,
            TIMER_CLIP_READ_RETRY,
            TIMER_CLIP_WRITE_RETRY,
        ] {
            let _ = KillTimer(hwnd, id);
        }
    }
}

fn apply_tray_timer_directive(hwnd: HWND, directive: TrayTimerDirective) {
    // SAFETY: Runs on the owner window's UI thread with a valid timer ID.
    unsafe {
        match directive {
            TrayTimerDirective::Schedule(interval_ms) => {
                SetTimer(hwnd, TIMER_TRAY_RETRY, interval_ms, None);
            }
            TrayTimerDirective::Stop => {
                let _ = KillTimer(hwnd, TIMER_TRAY_RETRY);
            }
            TrayTimerDirective::KeepRunning => {}
        }
    }
}

fn log_diagnostic(level: &str, msg: &str) {
    let log_path = Config::config_dir().join("crash.log");
    if let Some(parent) = log_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let mut st = SYSTEMTIME {
        wYear: 0,
        wMonth: 0,
        wDayOfWeek: 0,
        wDay: 0,
        wHour: 0,
        wMinute: 0,
        wSecond: 0,
        wMilliseconds: 0,
    };
    // SAFETY: Writes local timestamp into stack-owned SYSTEMTIME.
    unsafe {
        GetLocalTime(&mut st);
    }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&log_path) {
        let _ = writeln!(
            f,
            "[{:04}-{:02}-{:02} {:02}:{:02}:{:02} v{}] {level}: {msg}",
            st.wYear,
            st.wMonth,
            st.wDay,
            st.wHour,
            st.wMinute,
            st.wSecond,
            env!("CARGO_PKG_VERSION"),
        );
    }
}

fn install_panic_logger() {
    std::panic::set_hook(Box::new(|info| {
        log_diagnostic("PANIC", &info.to_string());
    }));
}

fn main() {
    install_panic_logger();

    let is_restarted = std::env::args().any(|a| a == RESTART_ARG);

    // Enforce single instance
    let mutex_name = to_wide(MUTEX_NAME);
    let mutex = unsafe { CreateMutexW(std::ptr::null(), 0, mutex_name.as_ptr()) };
    if mutex.is_null() {
        log_diagnostic("ERROR", "CreateMutexW failed at startup");
        return;
    }
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        // If launched manually while already running, wake the existing instance so it re-attaches
        // its tray icon (if lost) and notifies the user. Skip when Windows Restart Manager launched us.
        if !is_restarted {
            let class_name = to_wide(OWNER_CLASS);
            let existing = unsafe { FindWindowW(class_name.as_ptr(), std::ptr::null()) };
            if !existing.is_null() {
                unsafe {
                    let _ = PostMessageW(existing, WM_APP_WAKE, 0, 0);
                }
            }
        }
        unsafe { CloseHandle(mutex) };
        return;
    }

    // Register with Windows Restart Manager so Windows automatically restarts WebPShot after
    // Windows Update / installer restarts or unexpected recovery events.
    let restart_arg = to_wide(RESTART_ARG);
    unsafe {
        let _ = RegisterApplicationRestart(restart_arg.as_ptr(), 0);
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
        log_diagnostic(
            "ERROR",
            &format!("CreateWindowExW failed (last_error={})", unsafe {
                GetLastError()
            }),
        );
        unsafe { CloseHandle(mutex) };
        return;
    }

    let (cfg, cfg_mtime, initial_cfg_error) = match Config::load() {
        LoadOutcome::Loaded { config, mtime } => (config, mtime, None),
        LoadOutcome::InvalidOnDisk {
            config,
            mtime,
            error,
        } => (config, mtime, Some(error)),
    };

    let tray_owner = TrayOwner::new(hinstance, hwnd);
    let tray_handle = tray_owner.handle();

    let gate = Arc::new(FreshnessGate::new());
    let hwnd_raw = hwnd as usize;
    let worker = JobWorker::spawn(gate, move || {
        // SAFETY: `worker.shutdown()` joins this thread before `hwnd` or `AppState` is freed.
        unsafe {
            let _ = PostMessageW(hwnd_raw as HWND, WM_APP_JOB_READY, 0, 0);
        }
    });

    let state = AppState {
        hinstance,
        hwnd,
        cfg: cfg.clone(),
        cfg_mtime,
        last_invalid_cfg_mtime: if initial_cfg_error.is_some() {
            cfg_mtime
        } else {
            None
        },
        active_hotkeys: ActiveHotkeys::default(),
        tray_handle,
        tray_retry: TrayRetryState::default(),
        capturing: false,
        menu_open: false,
        deferred_capture: false,
        clip_listener_active: false,
        last_self_clip_seq: 0,
        last_seen_clip_seq: clipboard::sequence_number(),
        pending_read: None,
        pending_write: None,
        preview_session: None,
        worker,
    };

    let state_ptr = Box::into_raw(Box::new(RefCell::new(state)));
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);
    }

    let cell = unsafe { &*state_ptr };

    // Add tray icon; if Explorer isn't ready yet right after boot, retry with tiered backoff
    let added = tray_handle.add(&cfg);
    let directive = cell
        .borrow_mut()
        .tray_retry
        .on_initial_or_taskbar_created(added);
    apply_tray_timer_directive(hwnd, directive);

    if let Some(err) = initial_cfg_error {
        tray_handle.notify(
            APP_NAME,
            &format!("Using default settings (config.toml invalid): {err}"),
            false,
        );
    }

    let _ = apply_hotkeys_from_specs(cell, &cfg.hotkey, &cfg.clipboard_hotkey, true);
    if cfg.auto_convert_clipboard
        && let Err(e) = sync_clipboard_listener(cell, true)
    {
        cell.borrow_mut().cfg.auto_convert_clipboard = false;
        tray_handle.notify(
            APP_NAME,
            &format!("Auto-convert clipboard listener failed at startup: {e}"),
            false,
        );
    }

    let display_cfg = cell.borrow().display_config();
    tray_handle.refresh(&display_cfg);

    // Pure event-driven Win32 loop: 0% CPU and 0 wakeups while idle
    let mut msg: MSG = unsafe { std::mem::zeroed() };
    loop {
        let r = unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) };
        if r == 0 {
            break;
        }
        if r < 0 {
            log_diagnostic(
                "ERROR",
                &format!("GetMessageW returned {r} (last_error={})", unsafe {
                    GetLastError()
                }),
            );
            break;
        }
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    // Clean shutdown: stop timers, join worker before freeing state or icons (R3)
    unsafe {
        kill_all_timers(hwnd);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        let owned_cell = Box::from_raw(state_ptr);
        let mut owned = owned_cell.into_inner();
        owned.pending_read = None;
        owned.pending_write = None;
        owned.preview_session = None;
        owned.worker.shutdown();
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
    // SAFETY: `GWLP_USERDATA` points to live `RefCell<AppState>` until cleared after message loop exits.
    unsafe {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<AppState>;
        if ptr.is_null() {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }
        let cell = &*ptr;

        let taskbar_msg = TASKBAR_CREATED_MSG.load(Ordering::Relaxed);
        if taskbar_msg != 0 && msg == taskbar_msg {
            // R12: Reset retry counter and restart bounded retries if immediate add fails
            let (tray, cfg) = {
                let state = cell.borrow();
                (state.tray_handle, state.display_config())
            };
            let added = tray.add(&cfg);
            let directive = cell
                .borrow_mut()
                .tray_retry
                .on_initial_or_taskbar_created(added);
            apply_tray_timer_directive(hwnd, directive);
            return 0;
        }

        match msg {
            WM_HOTKEY => {
                match wparam as i32 {
                    HOTKEY_ID_CAPTURE => run_capture(cell),
                    HOTKEY_ID_CLIPBOARD => {
                        start_clipboard_read(cell, JobSource::ClipboardManual, 0, None, None, None)
                    }
                    _ => {}
                }
                0
            }
            WM_APP_TRAY => {
                let event = (lparam & 0xFFFF) as u32;
                match event {
                    NIN_SELECT | NIN_KEYSELECT => {
                        let busy = {
                            let state = cell.borrow();
                            state.capturing || state.menu_open
                        };
                        if !busy {
                            run_capture(cell);
                        }
                    }
                    WM_CONTEXTMENU => {
                        let busy = {
                            let state = cell.borrow();
                            state.capturing || state.menu_open
                        };
                        if busy {
                            return 0;
                        }
                        reload_config(cell, false);
                        let (cfg_snap, startup_on) = {
                            let mut state = cell.borrow_mut();
                            state.menu_open = true;
                            state.deferred_capture = false;
                            (state.display_config(), startup::is_enabled())
                        };
                        let cmd = tray::show_context_menu(hwnd, &cfg_snap, startup_on);
                        let run_deferred = {
                            let mut state = cell.borrow_mut();
                            state.menu_open = false;
                            let deferred = state.deferred_capture;
                            state.deferred_capture = false;
                            cmd == 0 && deferred
                        };
                        if cmd != 0 {
                            handle_menu_command(cell, cmd);
                        } else if run_deferred {
                            run_capture(cell);
                        }
                    }
                    _ => {}
                }
                0
            }
            WM_APP_WAKE => {
                // Second manual launch while already running: self-heal any missing tray icon
                // and let the user know WebPShot is active.
                let (tray, cfg) = {
                    let state = cell.borrow();
                    (state.tray_handle, state.display_config())
                };
                let added = tray.add(&cfg);
                let directive = cell
                    .borrow_mut()
                    .tray_retry
                    .on_initial_or_taskbar_created(added);
                apply_tray_timer_directive(hwnd, directive);
                if added {
                    tray.notify(
                        APP_NAME,
                        "WebPShot is already running in the system tray.",
                        false,
                    );
                }
                0
            }
            WM_SETTINGCHANGE => {
                if lparam != 0 && wide_ptr_eq(lparam as *const u16, "ImmersiveColorSet") {
                    tray::flush_menu_themes();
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
                match wparam {
                    TIMER_AUTO_CLIP => {
                        KillTimer(hwnd, TIMER_AUTO_CLIP);
                        let should_convert = {
                            let state = cell.borrow();
                            state.cfg.auto_convert_clipboard
                                && !state.capturing
                                && clipboard::has_convertible_image(true)
                                && clipboard::sequence_number() != state.last_self_clip_seq
                        };
                        if should_convert {
                            start_clipboard_read(
                                cell,
                                JobSource::ClipboardAuto,
                                0,
                                None,
                                None,
                                None,
                            );
                        }
                    }
                    TIMER_DELAYED_CAPTURE => {
                        KillTimer(hwnd, TIMER_DELAYED_CAPTURE);
                        run_capture(cell);
                    }
                    TIMER_CLIP_READ_RETRY => {
                        KillTimer(hwnd, TIMER_CLIP_READ_RETRY);
                        let pending = cell.borrow_mut().pending_read.take();
                        if let Some(p) = pending {
                            attempt_clipboard_read(cell, p);
                        }
                    }
                    TIMER_CLIP_WRITE_RETRY => {
                        KillTimer(hwnd, TIMER_CLIP_WRITE_RETRY);
                        let pending = cell.borrow_mut().pending_write.take();
                        if let Some(p) = pending {
                            attempt_clipboard_write(cell, p);
                        }
                    }
                    TIMER_TRAY_RETRY => {
                        let (tray, cfg) = {
                            let state = cell.borrow();
                            (state.tray_handle, state.display_config())
                        };
                        let added = tray.add(&cfg);
                        let directive = cell.borrow_mut().tray_retry.on_retry_tick(
                            added,
                            TRAY_FAST_ATTEMPTS,
                            TRAY_MAX_ATTEMPTS,
                        );
                        apply_tray_timer_directive(hwnd, directive);
                    }
                    _ => {}
                }
                0
            }
            WM_APP_JOB_READY => {
                handle_completed_job(cell);
                0
            }
            WM_APP_PREVIEW_COMPLETE => {
                handle_preview_complete(cell);
                0
            }
            WM_QUERYENDSESSION => 1,
            WM_ENDSESSION => {
                if wparam != 0 {
                    // Windows may terminate the process immediately after WM_ENDSESSION returns;
                    // shut down worker and remove tray icon synchronously here.
                    kill_all_timers(hwnd);
                    close_preview(cell);
                    let tray = {
                        let mut state = cell.borrow_mut();
                        state.pending_read = None;
                        state.pending_write = None;
                        state.worker.shutdown();
                        state.tray_handle
                    };
                    tray.remove();
                    PostQuitMessage(0);
                }
                0
            }
            WM_CLOSE => {
                DestroyWindow(hwnd);
                0
            }
            WM_DESTROY => {
                kill_all_timers(hwnd);
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

unsafe fn wide_ptr_eq(ptr: *const u16, expected: &str) -> bool {
    if ptr.is_null() {
        return false;
    }
    let mut i = 0usize;
    for unit in expected.encode_utf16() {
        // SAFETY: Caller passes a null-terminated UTF-16 string pointer from Windows.
        if unsafe { *ptr.add(i) } != unit {
            return false;
        }
        i += 1;
    }
    // SAFETY: Checks terminating NUL right after matching prefix.
    unsafe { *ptr.add(i) == 0 }
}
