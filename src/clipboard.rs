use crate::util::to_wide;
use crate::webp_enc::{
    ImageData, MAX_DECODED_BYTES, MAX_RAW_INPUT_BYTES, MAX_WEBP_DIM, Pixels,
    validate_image_dimensions,
};
use image::{AnimationDecoder, DynamicImage, ImageDecoder, ImageReader, Limits};
use std::fs::{self, File};
use std::io::BufReader;
use std::path::{Path, PathBuf};
use windows_sys::Win32::Foundation::{GlobalFree, HWND};
use windows_sys::Win32::Graphics::Gdi::{
    BI_BITFIELDS, BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, DIB_RGB_COLORS,
    DeleteDC, GetDIBits, GetObjectW, HBITMAP,
};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber,
    IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows_sys::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};

const CF_BITMAP: u32 = 2;
const CF_DIB: u32 = 8;
const CF_HDROP: u32 = 15;
const CF_DIBV5: u32 = 17;

#[derive(Debug)]
pub enum RawClipboardPayload {
    Png { bytes: Vec<u8>, has_fallback: bool },
    DibV5 { bytes: Vec<u8>, has_fallback: bool },
    Dib { bytes: Vec<u8>, has_fallback: bool },
    Bitmap(ImageData),
    Hdrop(Vec<u8>),
}

#[derive(Debug)]
pub struct ClipboardSnapshot {
    /// Sequence number sampled AFTER fetching clipboard data (accounts for delayed rendering)
    /// while the clipboard was still open.
    pub sequence: u32,
    pub payload: RawClipboardPayload,
    /// Stage index (0 = PNG, 1 = DIBV5, 2 = DIB, 3 = BITMAP, 4 = HDROP) so fallback retries
    /// advance strictly past any malformed preferred format.
    pub stage: u8,
}

#[derive(Debug)]
pub enum ClipboardReadTry {
    Busy,
    Empty,
    /// Clipboard sequence changed before reading a fallback stage; caller should drop silently.
    Stale,
    Ready(ClipboardSnapshot),
    Error(String),
}

#[derive(Debug, PartialEq, Eq)]
pub enum PublishTry {
    Busy,
    Stale,
    Published(u32),
    Error(String),
}

#[derive(Debug)]
pub enum DecodeClipboardOutcome {
    Image(ImageData),
    Empty,
    /// Preferred format failed to decode, but a lower-priority format existed on the same copy.
    NeedsFallback {
        next_stage: u8,
        prior_error: String,
    },
    Error(String),
}

pub fn png_clipboard_format() -> u32 {
    let name = to_wide("PNG");
    // SAFETY: Null-terminated UTF-16 string valid for call duration.
    unsafe { RegisterClipboardFormatW(name.as_ptr()) }
}

pub fn preferred_drop_effect_format() -> u32 {
    let name = to_wide("Preferred DropEffect");
    // SAFETY: Null-terminated UTF-16 string valid for call duration.
    unsafe { RegisterClipboardFormatW(name.as_ptr()) }
}

pub fn sequence_number() -> u32 {
    // SAFETY: Stateless Win32 query.
    unsafe { GetClipboardSequenceNumber() }
}

/// Fast non-locking check for whether the clipboard currently holds an image (excluding file drops).
pub fn has_convertible_image(exclude_file_drops: bool) -> bool {
    let png_fmt = png_clipboard_format();
    // SAFETY: IsClipboardFormatAvailable requires no clipboard lock.
    unsafe {
        if exclude_file_drops && IsClipboardFormatAvailable(CF_HDROP) != 0 {
            return false;
        }
        (png_fmt != 0 && IsClipboardFormatAvailable(png_fmt) != 0)
            || IsClipboardFormatAvailable(CF_DIBV5) != 0
            || IsClipboardFormatAvailable(CF_DIB) != 0
            || IsClipboardFormatAvailable(CF_BITMAP) != 0
    }
}

struct ClipboardGuard;

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        // SAFETY: Only constructed after a successful `OpenClipboard`.
        unsafe {
            CloseClipboard();
        }
    }
}

fn try_open_clipboard(owner: HWND) -> Option<ClipboardGuard> {
    // SAFETY: `owner` is a live top-level window owned by the calling thread.
    if unsafe { OpenClipboard(owner) != 0 } {
        Some(ClipboardGuard)
    } else {
        None
    }
}

/// Build the `CF_HDROP` `DROPFILES` payload bytes off the UI thread before acquiring clipboard lock.
pub fn build_hdrop_payload(path: &Path) -> Vec<u8> {
    // DROPFILES header: pFiles (u32 = 20), pt.x (i32 = 0), pt.y (i32 = 0), fNC (u32 = 0), fWide (u32 = 1)
    let mut buf = Vec::with_capacity(20 + 260);
    buf.extend_from_slice(&20u32.to_le_bytes());
    buf.extend_from_slice(&0i32.to_le_bytes());
    buf.extend_from_slice(&0i32.to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes());
    buf.extend_from_slice(&1u32.to_le_bytes());

    let path_str = path.to_string_lossy();
    for u in path_str.encode_utf16() {
        buf.extend_from_slice(&u.to_le_bytes());
    }
    // Double null terminator for UTF-16 file list
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf
}

struct GlobalMemGuard(*mut std::ffi::c_void);

impl GlobalMemGuard {
    fn alloc_bytes(payload: &[u8]) -> Result<Self, String> {
        // SAFETY: Allocates moveable global memory, copies `payload`, and frees on any failure.
        unsafe {
            let hmem = GlobalAlloc(GMEM_MOVEABLE, payload.len());
            if hmem.is_null() {
                return Err("GlobalAlloc failed".to_string());
            }
            let ptr = GlobalLock(hmem);
            if ptr.is_null() {
                GlobalFree(hmem);
                return Err("GlobalLock failed".to_string());
            }
            if !payload.is_empty() {
                std::ptr::copy_nonoverlapping(payload.as_ptr(), ptr.cast::<u8>(), payload.len());
            }
            GlobalUnlock(hmem);
            Ok(Self(hmem))
        }
    }

    fn raw(&self) -> *mut std::ffi::c_void {
        self.0
    }

    fn disarm(&mut self) {
        self.0 = std::ptr::null_mut();
    }
}

impl Drop for GlobalMemGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: Still owned by us (never transferred to SetClipboardData).
            unsafe {
                GlobalFree(self.0);
            }
        }
    }
}

/// Non-blocking single attempt to publish prebuilt `CF_HDROP` + `Preferred DropEffect` payloads
/// if and only if the job is still fresh and the clipboard sequence still equals `expected_seq`.
pub fn try_publish_hdrop_if_fresh(
    owner: HWND,
    hdrop_payload: &[u8],
    expected_seq: u32,
    is_still_current: impl FnOnce() -> bool,
) -> PublishTry {
    let drop_effect = 1u32.to_le_bytes();
    let drop_fmt = preferred_drop_effect_format();

    let Some(_guard) = try_open_clipboard(owner) else {
        return PublishTry::Busy;
    };

    // Recheck freshness *inside* the clipboard lock immediately before allocating/emptying
    if !is_still_current() || sequence_number() != expected_seq {
        return PublishTry::Stale;
    }

    // Pre-allocate HGLOBAL buffers BEFORE EmptyClipboard so OOM never wipes the user's clipboard
    let mut hdrop_mem = match GlobalMemGuard::alloc_bytes(hdrop_payload) {
        Ok(mem) => mem,
        Err(e) => return PublishTry::Error(e),
    };
    let mut effect_mem = if drop_fmt != 0 {
        GlobalMemGuard::alloc_bytes(&drop_effect).ok()
    } else {
        None
    };

    // SAFETY: Clipboard is currently open and owned by `owner`. Ownership of each HGLOBAL is
    // transferred to Windows iff `SetClipboardData` returns non-null; otherwise `GlobalMemGuard` frees it.
    unsafe {
        if EmptyClipboard() == 0 {
            return PublishTry::Error("EmptyClipboard failed".to_string());
        }
        if SetClipboardData(CF_HDROP, hdrop_mem.raw()).is_null() {
            return PublishTry::Error("SetClipboardData(CF_HDROP) failed".to_string());
        }
        hdrop_mem.disarm();

        // Preferred DropEffect is best-effort once CF_HDROP is already published so a secondary
        // failure can never cause `StagedFile` to delete the newly-published file.
        if drop_fmt != 0
            && let Some(ref mut em) = effect_mem
            && !SetClipboardData(drop_fmt, em.raw()).is_null()
        {
            em.disarm();
        }
    }

    // Sample sequence number BEFORE CloseClipboard so another app cannot interleave and be
    // mistakenly marked as WebPShot's own write.
    let published_seq = sequence_number();
    drop(_guard);
    PublishTry::Published(published_seq)
}

/// Non-blocking single attempt to snapshot the highest-priority raw clipboard payload at or after
/// `min_stage`, then close the clipboard immediately so decoding happens off the UI thread.
///
/// If `expected_seq` is `Some(seq)` (used during fallback after a malformed preferred format),
/// verifies the clipboard sequence has not changed before reading.
pub fn try_snapshot_clipboard(
    owner: HWND,
    allow_file_drop: bool,
    min_stage: u8,
    expected_seq: Option<u32>,
) -> ClipboardReadTry {
    let png_fmt = png_clipboard_format();
    let Some(_guard) = try_open_clipboard(owner) else {
        return ClipboardReadTry::Busy;
    };

    if let Some(req_seq) = expected_seq
        && sequence_number() != req_seq
    {
        return ClipboardReadTry::Stale;
    }

    // SAFETY: Clipboard is open for this scope; availability queries do not retain pointers.
    let (avail_png, avail_dibv5, avail_dib, avail_bitmap, avail_hdrop) = unsafe {
        (
            png_fmt != 0 && IsClipboardFormatAvailable(png_fmt) != 0,
            IsClipboardFormatAvailable(CF_DIBV5) != 0,
            IsClipboardFormatAvailable(CF_DIB) != 0,
            IsClipboardFormatAvailable(CF_BITMAP) != 0,
            allow_file_drop && IsClipboardFormatAvailable(CF_HDROP) != 0,
        )
    };

    let mut last_oversized: Option<String> = None;

    // Stage 0: Registered "PNG"
    if min_stage == 0 && avail_png {
        match read_global_bytes_bounded(png_fmt) {
            GlobalRead::Bytes(bytes) => {
                let seq = sequence_number();
                let has_fallback = avail_dibv5 || avail_dib || avail_bitmap || avail_hdrop;
                return ClipboardReadTry::Ready(ClipboardSnapshot {
                    sequence: seq,
                    payload: RawClipboardPayload::Png {
                        bytes,
                        has_fallback,
                    },
                    stage: 0,
                });
            }
            GlobalRead::TooLarge(msg) => last_oversized = Some(msg),
            GlobalRead::Missing => {}
        }
    }

    // Stage 1: CF_DIBV5
    if min_stage <= 1 && avail_dibv5 {
        match read_global_bytes_bounded(CF_DIBV5) {
            GlobalRead::Bytes(bytes) => {
                let seq = sequence_number();
                let has_fallback = avail_dib || avail_bitmap || avail_hdrop;
                return ClipboardReadTry::Ready(ClipboardSnapshot {
                    sequence: seq,
                    payload: RawClipboardPayload::DibV5 {
                        bytes,
                        has_fallback,
                    },
                    stage: 1,
                });
            }
            GlobalRead::TooLarge(msg) => last_oversized = Some(msg),
            GlobalRead::Missing => {}
        }
    }

    // Stage 2: CF_DIB
    if min_stage <= 2 && avail_dib {
        match read_global_bytes_bounded(CF_DIB) {
            GlobalRead::Bytes(bytes) => {
                let seq = sequence_number();
                let has_fallback = avail_bitmap || avail_hdrop;
                return ClipboardReadTry::Ready(ClipboardSnapshot {
                    sequence: seq,
                    payload: RawClipboardPayload::Dib {
                        bytes,
                        has_fallback,
                    },
                    stage: 2,
                });
            }
            GlobalRead::TooLarge(msg) => last_oversized = Some(msg),
            GlobalRead::Missing => {}
        }
    }

    // Stage 3: CF_BITMAP (materialized via GetDIBits while clipboard is still open; handle never escapes)
    if min_stage <= 3 && avail_bitmap {
        // SAFETY: Clipboard is open; `hbmp` is only read synchronously within this block.
        let hbmp = unsafe { GetClipboardData(CF_BITMAP) as HBITMAP };
        if !hbmp.is_null() {
            match read_hbitmap(hbmp) {
                Ok(img) => {
                    let seq = sequence_number();
                    return ClipboardReadTry::Ready(ClipboardSnapshot {
                        sequence: seq,
                        payload: RawClipboardPayload::Bitmap(img),
                        stage: 3,
                    });
                }
                Err(msg) => last_oversized = Some(msg),
            }
        }
    }

    // Stage 4: CF_HDROP (Explorer file copy; disk decode happens off the UI thread)
    if min_stage <= 4 && avail_hdrop {
        match read_global_bytes_bounded(CF_HDROP) {
            GlobalRead::Bytes(bytes) => {
                let seq = sequence_number();
                return ClipboardReadTry::Ready(ClipboardSnapshot {
                    sequence: seq,
                    payload: RawClipboardPayload::Hdrop(bytes),
                    stage: 4,
                });
            }
            GlobalRead::TooLarge(msg) => last_oversized = Some(msg),
            GlobalRead::Missing => {}
        }
    }

    if let Some(err) = last_oversized {
        ClipboardReadTry::Error(err)
    } else {
        ClipboardReadTry::Empty
    }
}

/// Decode a snapshotted raw clipboard payload completely off the UI thread.
pub fn decode_snapshot_payload(payload: RawClipboardPayload, stage: u8) -> DecodeClipboardOutcome {
    match payload {
        RawClipboardPayload::Png {
            bytes,
            has_fallback,
        } => match decode_png(&bytes) {
            Ok(img) => DecodeClipboardOutcome::Image(img),
            Err(e) if has_fallback => DecodeClipboardOutcome::NeedsFallback {
                next_stage: stage + 1,
                prior_error: e,
            },
            Err(e) => DecodeClipboardOutcome::Error(e),
        },
        RawClipboardPayload::DibV5 {
            bytes,
            has_fallback,
        }
        | RawClipboardPayload::Dib {
            bytes,
            has_fallback,
        } => match decode_dib(&bytes) {
            Ok(img) => DecodeClipboardOutcome::Image(img),
            Err(e) if has_fallback => DecodeClipboardOutcome::NeedsFallback {
                next_stage: stage + 1,
                prior_error: e,
            },
            Err(e) => DecodeClipboardOutcome::Error(e),
        },
        RawClipboardPayload::Bitmap(img) => DecodeClipboardOutcome::Image(img),
        RawClipboardPayload::Hdrop(raw) => decode_hdrop_file(&raw),
    }
}

fn decode_hdrop_file(raw: &[u8]) -> DecodeClipboardOutcome {
    let paths = parse_hdrop_paths(raw);
    let mut image_paths = Vec::new();
    let mut has_webp = false;

    for p in paths {
        if !p.is_file() {
            continue;
        }
        let ext = p
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase());
        match ext.as_deref() {
            Some("png" | "jpg" | "jpeg" | "gif" | "bmp") => image_paths.push(p),
            Some("webp") => has_webp = true,
            _ => {}
        }
    }

    if image_paths.len() == 1 {
        match decode_image_file(&image_paths[0]) {
            Ok(img) => DecodeClipboardOutcome::Image(img),
            Err(e) => DecodeClipboardOutcome::Error(e),
        }
    } else if image_paths.len() > 1 {
        DecodeClipboardOutcome::Error("Select a single image file to convert.".to_string())
    } else if has_webp {
        DecodeClipboardOutcome::Error("Clipboard already contains a WebP file.".to_string())
    } else {
        DecodeClipboardOutcome::Empty
    }
}

enum GlobalRead {
    Bytes(Vec<u8>),
    TooLarge(String),
    Missing,
}

fn read_global_bytes_bounded(fmt: u32) -> GlobalRead {
    // SAFETY: Caller holds an active `OpenClipboard`. Memory handle is locked, copied to owned
    // `Vec<u8>` (only if within `MAX_RAW_INPUT_BYTES`), and unlocked before returning.
    unsafe {
        let handle = GetClipboardData(fmt);
        if handle.is_null() {
            return GlobalRead::Missing;
        }
        let size = GlobalSize(handle);
        if size == 0 {
            return GlobalRead::Missing;
        }
        if size > MAX_RAW_INPUT_BYTES {
            return GlobalRead::TooLarge(format!(
                "Clipboard image ({} MiB) exceeds {} MiB raw buffer limit",
                size / (1024 * 1024),
                MAX_RAW_INPUT_BYTES / (1024 * 1024)
            ));
        }
        let ptr = GlobalLock(handle);
        if ptr.is_null() {
            return GlobalRead::Missing;
        }
        let bytes = std::slice::from_raw_parts(ptr.cast::<u8>(), size).to_vec();
        GlobalUnlock(handle);
        GlobalRead::Bytes(bytes)
    }
}

fn parse_hdrop_paths(data: &[u8]) -> Vec<PathBuf> {
    if data.len() < 20 {
        return Vec::new();
    }
    let p_files = u32::from_le_bytes(data[0..4].try_into().unwrap()) as usize;
    let f_wide = u32::from_le_bytes(data[16..20].try_into().unwrap()) != 0;
    if p_files < 20 || p_files >= data.len() {
        return Vec::new();
    }
    let tail = &data[p_files..];

    let mut out = Vec::new();
    if f_wide {
        let (pairs, _) = tail.as_chunks::<2>();
        let mut units = Vec::with_capacity(pairs.len());
        for &[lo, hi] in pairs {
            units.push(u16::from_le_bytes([lo, hi]));
        }
        let mut start = 0;
        while start < units.len() {
            let end = units[start..]
                .iter()
                .position(|&c| c == 0)
                .map(|rel| start + rel)
                .unwrap_or(units.len());
            if end == start {
                break; // double-null terminator
            }
            let s = String::from_utf16_lossy(&units[start..end]);
            out.push(PathBuf::from(s));
            start = end + 1;
        }
    } else {
        let mut start = 0;
        while start < tail.len() {
            let end = tail[start..]
                .iter()
                .position(|&b| b == 0)
                .map(|rel| start + rel)
                .unwrap_or(tail.len());
            if end == start {
                break;
            }
            let s = String::from_utf8_lossy(&tail[start..end]);
            out.push(PathBuf::from(s.into_owned()));
            start = end + 1;
        }
    }
    out
}

pub fn decode_image_file(path: &Path) -> Result<ImageData, String> {
    let meta = fs::metadata(path).map_err(|e| format!("Could not stat image file: {e}"))?;
    if meta.len() > MAX_RAW_INPUT_BYTES as u64 {
        return Err(format!(
            "Image file ({} MiB) exceeds {} MiB limit",
            meta.len() / (1024 * 1024),
            MAX_RAW_INPUT_BYTES / (1024 * 1024)
        ));
    }

    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase());

    // Special-case GIF so animated GIFs aren't silently flattened to a single frame
    if ext.as_deref() == Some("gif") {
        let file = File::open(path).map_err(|e| format!("Could not open GIF: {e}"))?;
        let decoder = image::codecs::gif::GifDecoder::new(BufReader::new(file))
            .map_err(|e| format!("Invalid GIF: {e}"))?;
        let (gw, gh) = decoder.dimensions();
        validate_image_dimensions(gw, gh, 4)?;
        let mut frames = decoder.into_frames();
        let first = frames
            .next()
            .ok_or_else(|| "GIF contains no frames".to_string())?
            .map_err(|e| format!("Could not decode GIF frame: {e}"))?;
        if frames.next().is_some() {
            return Err("Skipped animated GIF (WebPShot only converts static images).".to_string());
        }
        let buf = first.into_buffer();
        let (w, h) = buf.dimensions();
        validate_image_dimensions(w, h, 4)?;
        let pixels = compact_rgba_if_opaque(buf.as_raw());
        return Ok(ImageData {
            width: w,
            height: h,
            pixels,
        });
    }

    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_WEBP_DIM);
    limits.max_image_height = Some(MAX_WEBP_DIM);
    limits.max_alloc = Some(MAX_DECODED_BYTES as u64);

    let mut reader = ImageReader::open(path)
        .map_err(|e| format!("Could not open image file: {e}"))?
        .with_guessed_format()
        .map_err(|e| format!("Could not detect image format: {e}"))?;
    reader.limits(limits);

    let mut decoder = reader
        .into_decoder()
        .map_err(|e| format!("Unsupported image file: {e}"))?;
    let (dw, dh) = decoder.dimensions();
    let bpp = if decoder.color_type().has_alpha() {
        4
    } else {
        3
    };
    validate_image_dimensions(dw, dh, bpp)?;

    let orientation = decoder.orientation().ok();
    let mut dyn_img = DynamicImage::from_decoder(decoder)
        .map_err(|e| format!("Could not decode image file: {e}"))?;
    if let Some(ori) = orientation {
        dyn_img.apply_orientation(ori);
    }

    let w = dyn_img.width();
    let h = dyn_img.height();
    let pixels = if dyn_img.color().has_alpha() {
        validate_image_dimensions(w, h, 4)?;
        let rgba = dyn_img.into_rgba8();
        compact_rgba_if_opaque(rgba.as_raw())
    } else {
        validate_image_dimensions(w, h, 3)?;
        Pixels::Rgb(dyn_img.into_rgb8().into_raw())
    };

    Ok(ImageData {
        width: w,
        height: h,
        pixels,
    })
}

pub fn decode_png(data: &[u8]) -> Result<ImageData, String> {
    if data.len() > MAX_RAW_INPUT_BYTES {
        return Err("PNG data exceeds raw buffer limit".to_string());
    }
    let limits = png::Limits {
        bytes: MAX_DECODED_BYTES,
    };
    let mut decoder = png::Decoder::new_with_limits(std::io::Cursor::new(data), limits);
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder
        .read_info()
        .map_err(|e| format!("PNG decode header failed: {e}"))?;

    let (out_color, _) = reader.output_color_type();
    let header_w = reader.info().width;
    let header_h = reader.info().height;
    let out_bpp = match out_color {
        png::ColorType::Rgb => 3,
        png::ColorType::Rgba => 4,
        png::ColorType::Grayscale => 3,
        png::ColorType::GrayscaleAlpha => 4,
        other => return Err(format!("Unsupported expanded PNG color type: {other:?}")),
    };
    validate_image_dimensions(header_w, header_h, out_bpp)?;

    let buf_size = reader
        .output_buffer_size()
        .ok_or_else(|| "PNG output buffer size overflow".to_string())?;
    if buf_size > MAX_DECODED_BYTES {
        return Err("PNG decoded frame exceeds memory budget".to_string());
    }
    let mut buf = vec![0u8; buf_size];
    let info = reader
        .next_frame(&mut buf)
        .map_err(|e| format!("PNG decode frame failed: {e}"))?;
    let bytes = &buf[..info.buffer_size()];
    let w = info.width;
    let h = info.height;

    let raw_bpp = match info.color_type {
        png::ColorType::Rgb => 3,
        png::ColorType::Rgba => 4,
        png::ColorType::Grayscale => 1,
        png::ColorType::GrayscaleAlpha => 2,
        other => return Err(format!("Unsupported expanded PNG color type: {other:?}")),
    };
    let expected_raw = (w as usize)
        .checked_mul(h as usize)
        .and_then(|px| px.checked_mul(raw_bpp))
        .ok_or_else(|| "PNG pixel count overflow".to_string())?;
    if bytes.len() < expected_raw {
        return Err("Truncated PNG frame data".to_string());
    }

    let pixels = match info.color_type {
        png::ColorType::Rgb => Pixels::Rgb(bytes[..expected_raw].to_vec()),
        png::ColorType::Rgba => compact_rgba_if_opaque(&bytes[..expected_raw]),
        png::ColorType::Grayscale => {
            let rgb_bytes = validate_image_dimensions(w, h, 3)?;
            let mut rgb = Vec::with_capacity(rgb_bytes);
            for &g in &bytes[..expected_raw] {
                rgb.extend_from_slice(&[g, g, g]);
            }
            Pixels::Rgb(rgb)
        }
        png::ColorType::GrayscaleAlpha => {
            let rgba_bytes = validate_image_dimensions(w, h, 4)?;
            let mut rgba = Vec::with_capacity(rgba_bytes);
            let (pairs, _) = bytes[..expected_raw].as_chunks::<2>();
            for &[g, a] in pairs {
                rgba.extend_from_slice(&[g, g, g, a]);
            }
            compact_rgba_if_opaque(&rgba)
        }
        other => return Err(format!("Unsupported expanded PNG color type: {other:?}")),
    };

    Ok(ImageData {
        width: w,
        height: h,
        pixels,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AlphaMode {
    None,
    /// Alpha mask explicitly declared in the BITMAPV4/V5 header. Must preserve zero & partial alpha.
    Explicit(u32),
    /// Ambiguous 32-bit V4/V5 `BI_RGB` header with `bV5AlphaMask == 0`; ignore all-zero GDI padding.
    HeuristicHighByte,
}

pub fn decode_dib(data: &[u8]) -> Result<ImageData, String> {
    if data.len() < 40 {
        return Err("DIB too small".to_string());
    }
    if data.len() > MAX_RAW_INPUT_BYTES {
        return Err("DIB exceeds raw buffer limit".to_string());
    }
    let bi_size = u32::from_le_bytes(data[0..4].try_into().unwrap()) as usize;
    if bi_size < 40 || bi_size > data.len() {
        return Err("Invalid DIB header size".to_string());
    }
    let width = i32::from_le_bytes(data[4..8].try_into().unwrap());
    let height_raw = i32::from_le_bytes(data[8..12].try_into().unwrap());
    let bit_count = u16::from_le_bytes(data[14..16].try_into().unwrap());
    let compression = u32::from_le_bytes(data[16..20].try_into().unwrap());
    let clr_used = u32::from_le_bytes(data[32..36].try_into().unwrap()) as usize;

    if width <= 0 || height_raw == 0 || height_raw == i32::MIN {
        return Err("Invalid DIB dimensions".to_string());
    }
    let w = width as u32;
    let top_down = height_raw < 0;
    let h = height_raw.unsigned_abs();

    let palette_bytes = clr_used
        .checked_mul(4)
        .ok_or_else(|| "DIB palette size overflow".to_string())?;
    let mut pixel_offset = bi_size
        .checked_add(palette_bytes)
        .ok_or_else(|| "DIB pixel offset overflow".to_string())?;

    let (mut r_mask, mut g_mask, mut b_mask) = (0x00FF0000u32, 0x0000FF00u32, 0x000000FFu32);
    let mut alpha_mode = AlphaMode::None;

    if compression == BI_BITFIELDS {
        if bi_size == 40 {
            if data.len() < 52 {
                return Err("Truncated BITFIELDS masks".to_string());
            }
            r_mask = u32::from_le_bytes(data[40..44].try_into().unwrap());
            g_mask = u32::from_le_bytes(data[44..48].try_into().unwrap());
            b_mask = u32::from_le_bytes(data[48..52].try_into().unwrap());
            pixel_offset = pixel_offset
                .checked_add(12)
                .ok_or_else(|| "DIB BITFIELDS offset overflow".to_string())?;
        } else if bi_size == 52 {
            // BITMAPV2INFOHEADER: R/G/B masks without alpha mask
            r_mask = u32::from_le_bytes(data[40..44].try_into().unwrap());
            g_mask = u32::from_le_bytes(data[44..48].try_into().unwrap());
            b_mask = u32::from_le_bytes(data[48..52].try_into().unwrap());
        } else if bi_size >= 56 {
            r_mask = u32::from_le_bytes(data[40..44].try_into().unwrap());
            g_mask = u32::from_le_bytes(data[44..48].try_into().unwrap());
            b_mask = u32::from_le_bytes(data[48..52].try_into().unwrap());
            let explicit_a = u32::from_le_bytes(data[52..56].try_into().unwrap());
            if explicit_a != 0 {
                alpha_mode = AlphaMode::Explicit(explicit_a);
            }
        } else {
            return Err("Invalid BITFIELDS DIB header size".to_string());
        }
        if r_mask == 0 || g_mask == 0 || b_mask == 0 {
            return Err("Invalid zero channel mask in BITFIELDS DIB".to_string());
        }
    } else if compression == BI_RGB && bi_size >= 56 {
        let explicit_a = u32::from_le_bytes(data[52..56].try_into().unwrap());
        if explicit_a != 0 {
            alpha_mode = AlphaMode::Explicit(explicit_a);
        } else if bit_count == 32 && bi_size >= 108 {
            alpha_mode = AlphaMode::HeuristicHighByte;
        }
    }

    // Handle BITMAPV5HEADER embedded/linked ICC profile placed immediately after header
    if bi_size >= 124 {
        const PROFILE_LINKED: u32 = 0x4C49_4E4B; // 'LINK'
        const PROFILE_EMBEDDED: u32 = 0x4D42_4544; // 'MBED'
        let cs_type = u32::from_le_bytes(data[56..60].try_into().unwrap());
        let profile_data = u32::from_le_bytes(data[112..116].try_into().unwrap()) as usize;
        let profile_size = u32::from_le_bytes(data[116..120].try_into().unwrap()) as usize;
        if (cs_type == PROFILE_EMBEDDED || cs_type == PROFILE_LINKED)
            && profile_data == bi_size
            && profile_size > 0
        {
            let next = pixel_offset
                .checked_add(profile_size)
                .ok_or_else(|| "DIB ICC profile offset overflow".to_string())?;
            if next <= data.len() {
                pixel_offset = next;
            }
        }
    }

    if pixel_offset >= data.len() {
        return Err("DIB pixel offset out of bounds".to_string());
    }
    let src = &data[pixel_offset..];

    match (bit_count, compression) {
        (24, BI_RGB) => {
            let out_bytes = validate_image_dimensions(w, h, 3)?;
            let unpadded = (w as usize)
                .checked_mul(3)
                .ok_or_else(|| "24-bit DIB row overflow".to_string())?;
            let stride = unpadded
                .checked_add(3)
                .map(|v| v & !3)
                .ok_or_else(|| "24-bit DIB stride overflow".to_string())?;
            let needed = stride
                .checked_mul(h as usize)
                .ok_or_else(|| "24-bit DIB size overflow".to_string())?;
            if src.len() < needed {
                return Err("Truncated 24-bit DIB".to_string());
            }

            let mut rgb = vec![0u8; out_bytes];
            for y in 0..h as usize {
                let src_y = if top_down { y } else { h as usize - 1 - y };
                let row = &src[src_y * stride..src_y * stride + unpadded];
                let dst_row = &mut rgb[y * unpadded..(y + 1) * unpadded];
                let (src_px, _) = row.as_chunks::<3>();
                let (dst_px, _) = dst_row.as_chunks_mut::<3>();
                for (&[b, g, r], dst) in src_px.iter().zip(dst_px.iter_mut()) {
                    *dst = [r, g, b];
                }
            }
            Ok(ImageData {
                width: w,
                height: h,
                pixels: Pixels::Rgb(rgb),
            })
        }
        (32, BI_RGB) | (32, BI_BITFIELDS) => {
            let out_bytes = validate_image_dimensions(w, h, 4)?;
            let stride = (w as usize)
                .checked_mul(4)
                .ok_or_else(|| "32-bit DIB stride overflow".to_string())?;
            let needed = stride
                .checked_mul(h as usize)
                .ok_or_else(|| "32-bit DIB size overflow".to_string())?;
            if src.len() < needed {
                return Err("Truncated 32-bit DIB".to_string());
            }

            let mut rgba = vec![0u8; out_bytes];
            let mut any_nonzero_alpha = false;
            let mut any_nonopaque_alpha = false;

            for y in 0..h as usize {
                let src_y = if top_down { y } else { h as usize - 1 - y };
                let row = &src[src_y * stride..(src_y + 1) * stride];
                let dst_row = &mut rgba[y * stride..(y + 1) * stride];
                let (src_px, _) = row.as_chunks::<4>();
                let (dst_px, _) = dst_row.as_chunks_mut::<4>();
                for (&raw_px, dst) in src_px.iter().zip(dst_px.iter_mut()) {
                    let px = u32::from_le_bytes(raw_px);
                    let r = extract_channel(px, r_mask);
                    let g = extract_channel(px, g_mask);
                    let b = extract_channel(px, b_mask);
                    let a = match alpha_mode {
                        AlphaMode::Explicit(mask) => extract_channel(px, mask),
                        AlphaMode::HeuristicHighByte => extract_channel(px, 0xFF000000),
                        AlphaMode::None => 255,
                    };
                    if a != 0 {
                        any_nonzero_alpha = true;
                    }
                    if a != 255 {
                        any_nonopaque_alpha = true;
                    }
                    *dst = [r, g, b, a];
                }
            }

            let keep_alpha = match alpha_mode {
                // Explicit mask: preserve transparency even if every pixel has alpha == 0
                AlphaMode::Explicit(_) => any_nonopaque_alpha,
                // Ambiguous GDI header: ignore all-zero padding bytes
                AlphaMode::HeuristicHighByte => any_nonzero_alpha && any_nonopaque_alpha,
                AlphaMode::None => false,
            };

            let pixels = if keep_alpha {
                Pixels::Rgba(rgba)
            } else {
                rgba_to_rgb(&rgba)
            };

            Ok(ImageData {
                width: w,
                height: h,
                pixels,
            })
        }
        _ => Err(format!(
            "Unsupported DIB format ({bit_count}bpp, compression {compression})"
        )),
    }
}

fn read_hbitmap(hbmp: HBITMAP) -> Result<ImageData, String> {
    // SAFETY: Caller holds open clipboard; `hbmp` is read synchronously into an owned buffer and
    // temporary memory DC is always deleted before returning.
    unsafe {
        let mut bm: BITMAP = std::mem::zeroed();
        if GetObjectW(
            hbmp as *mut _,
            std::mem::size_of::<BITMAP>() as i32,
            (&mut bm as *mut BITMAP).cast(),
        ) == 0
        {
            return Err("Could not inspect clipboard bitmap".to_string());
        }
        if bm.bmWidth <= 0 || bm.bmHeight <= 0 {
            return Err("Clipboard bitmap has invalid dimensions".to_string());
        }
        let w = bm.bmWidth as u32;
        let h = bm.bmHeight as u32;
        let bgra_bytes = validate_image_dimensions(w, h, 4)?;
        let rgb_bytes = validate_image_dimensions(w, h, 3)?;

        let hdc = CreateCompatibleDC(std::ptr::null_mut());
        if hdc.is_null() {
            return Err("CreateCompatibleDC failed for clipboard bitmap".to_string());
        }

        let mut bi: BITMAPINFO = std::mem::zeroed();
        bi.bmiHeader = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w as i32,
            biHeight: -(h as i32), // top-down
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..std::mem::zeroed()
        };

        let mut bgra = vec![0u8; bgra_bytes];
        let lines = GetDIBits(
            hdc,
            hbmp,
            0,
            h,
            bgra.as_mut_ptr().cast(),
            &mut bi,
            DIB_RGB_COLORS,
        );
        DeleteDC(hdc);
        if lines != h as i32 {
            return Err("Partial or failed GetDIBits read on clipboard bitmap".to_string());
        }

        let mut rgb = Vec::with_capacity(rgb_bytes);
        let (pixels, _) = bgra.as_chunks::<4>();
        for &[b, g, r, _] in pixels {
            rgb.extend_from_slice(&[r, g, b]);
        }
        Ok(ImageData {
            width: w,
            height: h,
            pixels: Pixels::Rgb(rgb),
        })
    }
}

fn extract_channel(px: u32, mask: u32) -> u8 {
    if mask == 0 {
        return 0;
    }
    let shift = mask.trailing_zeros();
    let max_val = (mask >> shift) as u64;
    let v = ((px & mask) >> shift) as u64;
    if max_val == 255 {
        v as u8
    } else {
        (v * 255 + max_val / 2).checked_div(max_val).unwrap_or(0) as u8
    }
}

fn compact_rgba_if_opaque(rgba: &[u8]) -> Pixels {
    let (chunks, _) = rgba.as_chunks::<4>();
    let has_transparency = chunks.iter().any(|px| px[3] < 255);
    if has_transparency {
        Pixels::Rgba(rgba.to_vec())
    } else {
        rgba_to_rgb(rgba)
    }
}

fn rgba_to_rgb(rgba: &[u8]) -> Pixels {
    let (chunks, _) = rgba.as_chunks::<4>();
    let mut rgb = Vec::with_capacity(chunks.len() * 3);
    for &[r, g, b, _] in chunks {
        rgb.extend_from_slice(&[r, g, b]);
    }
    Pixels::Rgb(rgb)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::webp_enc::encode_best_webp;
    use libwebp_sys as webp;

    fn make_dibv5_32(
        width: i32,
        height: i32,
        compression: u32,
        alpha_mask: u32,
        pixels_le: &[u32],
    ) -> Vec<u8> {
        let header_size = 124usize;
        let mut dib = vec![0u8; header_size + pixels_le.len() * 4];
        dib[0..4].copy_from_slice(&(header_size as u32).to_le_bytes());
        dib[4..8].copy_from_slice(&width.to_le_bytes());
        dib[8..12].copy_from_slice(&height.to_le_bytes());
        dib[12..14].copy_from_slice(&1u16.to_le_bytes());
        dib[14..16].copy_from_slice(&32u16.to_le_bytes());
        dib[16..20].copy_from_slice(&compression.to_le_bytes());
        dib[40..44].copy_from_slice(&0x00FF0000u32.to_le_bytes());
        dib[44..48].copy_from_slice(&0x0000FF00u32.to_le_bytes());
        dib[48..52].copy_from_slice(&0x000000FFu32.to_le_bytes());
        dib[52..56].copy_from_slice(&alpha_mask.to_le_bytes());
        for (i, &px) in pixels_le.iter().enumerate() {
            let off = header_size + i * 4;
            dib[off..off + 4].copy_from_slice(&px.to_le_bytes());
        }
        dib
    }

    #[test]
    fn hdrop_payload_structure() {
        let p = Path::new(r"C:\Temp\test.webp");
        let payload = build_hdrop_payload(p);
        assert_eq!(u32::from_le_bytes(payload[0..4].try_into().unwrap()), 20);
        assert_eq!(u32::from_le_bytes(payload[16..20].try_into().unwrap()), 1);
        assert_eq!(&payload[payload.len() - 4..], &[0, 0, 0, 0]);
    }

    #[test]
    fn decodes_bottom_up_24bit_dib() {
        let mut dib = vec![0u8; 40 + 16];
        dib[0..4].copy_from_slice(&40u32.to_le_bytes());
        dib[4..8].copy_from_slice(&2i32.to_le_bytes());
        dib[8..12].copy_from_slice(&2i32.to_le_bytes());
        dib[12..14].copy_from_slice(&1u16.to_le_bytes());
        dib[14..16].copy_from_slice(&24u16.to_le_bytes());
        dib[40..46].copy_from_slice(&[255, 0, 0, 0, 255, 0]);
        dib[48..54].copy_from_slice(&[0, 0, 255, 255, 255, 255]);

        let img = decode_dib(&dib).expect("decode 24-bit DIB");
        assert_eq!((img.width, img.height), (2, 2));
        match img.pixels {
            Pixels::Rgb(rgb) => {
                assert_eq!(&rgb[0..3], &[255, 0, 0]);
                assert_eq!(&rgb[3..6], &[255, 255, 255]);
                assert_eq!(&rgb[6..9], &[0, 0, 255]);
                assert_eq!(&rgb[9..12], &[0, 255, 0]);
            }
            _ => panic!("expected RGB"),
        }
    }

    #[test]
    fn r6_preserves_explicit_zero_alpha_through_webp_roundtrip() {
        // 1x1 32-bit DIBV5 with BI_BITFIELDS, alpha mask 0xFF000000 and pixel 0x00FF0000
        let dib = make_dibv5_32(1, -1, BI_BITFIELDS, 0xFF000000, &[0x00FF0000]);
        let img = decode_dib(&dib).expect("decode explicit transparent DIBV5");
        match &img.pixels {
            Pixels::Rgba(rgba) => {
                assert_eq!(rgba.as_slice(), &[255, 0, 0, 0]);
            }
            Pixels::Rgb(_) => panic!("explicit alpha=0 must NOT be flattened to opaque RGB"),
        }

        let encoded = encode_best_webp(&img, 90, 1).expect("encode transparent webp");
        unsafe {
            let mut dw = 0;
            let mut dh = 0;
            let decoded = webp::WebPDecodeRGBA(
                encoded.bytes.as_ptr(),
                encoded.bytes.len(),
                &mut dw,
                &mut dh,
            );
            assert!(!decoded.is_null());
            assert_eq!((dw, dh), (1, 1));
            let px = std::slice::from_raw_parts(decoded, 4);
            assert_eq!(px[3], 0, "decoded WebP alpha must remain 0");
            webp::WebPFree(decoded.cast());
        }
    }

    #[test]
    fn r6_mixed_opaque_and_maskless_dib_cases() {
        // Mixed alpha with explicit mask
        let mixed = make_dibv5_32(
            3,
            -1,
            BI_BITFIELDS,
            0xFF000000,
            &[0x00FF0000, 0x8000FF00, 0xFF0000FF],
        );
        match decode_dib(&mixed).unwrap().pixels {
            Pixels::Rgba(rgba) => {
                assert_eq!(rgba[3], 0);
                assert_eq!(rgba[7], 128);
                assert_eq!(rgba[11], 255);
            }
            _ => panic!("expected RGBA"),
        }

        // Fully opaque explicit mask -> compacts to RGB
        let opaque = make_dibv5_32(1, -1, BI_BITFIELDS, 0xFF000000, &[0xFF112233]);
        assert!(matches!(
            decode_dib(&opaque).unwrap().pixels,
            Pixels::Rgb(_)
        ));

        // Maskless BI_RGB V5 with all-zero GDI padding -> treated as opaque RGB
        let padded = make_dibv5_32(2, -1, BI_RGB, 0, &[0x00FF0000, 0x0000FF00]);
        assert!(matches!(
            decode_dib(&padded).unwrap().pixels,
            Pixels::Rgb(_)
        ));
    }

    #[test]
    fn r5_rejects_oversized_and_truncated_dib_and_png_headers() {
        // DIB with width > 16383 (header only, no huge allocation!)
        let mut big_dib = vec![0u8; 40];
        big_dib[0..4].copy_from_slice(&40u32.to_le_bytes());
        big_dib[4..8].copy_from_slice(&16384i32.to_le_bytes());
        big_dib[8..12].copy_from_slice(&1i32.to_le_bytes());
        big_dib[14..16].copy_from_slice(&32u16.to_le_bytes());
        assert!(decode_dib(&big_dib).is_err());

        // DIB with height == i32::MIN
        let mut min_dib = big_dib.clone();
        min_dib[4..8].copy_from_slice(&4i32.to_le_bytes());
        min_dib[8..12].copy_from_slice(&i32::MIN.to_le_bytes());
        assert!(decode_dib(&min_dib).is_err());

        // DIB with zero dimensions
        let mut zero_dib = big_dib.clone();
        zero_dib[4..8].copy_from_slice(&0i32.to_le_bytes());
        assert!(decode_dib(&zero_dib).is_err());

        // Truncated 24-bit DIB
        let mut trunc_dib = vec![0u8; 44];
        trunc_dib[0..4].copy_from_slice(&40u32.to_le_bytes());
        trunc_dib[4..8].copy_from_slice(&10i32.to_le_bytes());
        trunc_dib[8..12].copy_from_slice(&10i32.to_le_bytes());
        trunc_dib[14..16].copy_from_slice(&24u16.to_le_bytes());
        assert!(decode_dib(&trunc_dib).is_err());

        // Oversized PNG IHDR header (16384x1) rejected before frame allocation
        let mut fake_png = Vec::new();
        fake_png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&16384u32.to_be_bytes());
        ihdr.extend_from_slice(&1u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]); // 8-bit RGBA
        fake_png.extend_from_slice(&(ihdr.len() as u32).to_be_bytes());
        fake_png.extend_from_slice(b"IHDR");
        fake_png.extend_from_slice(&ihdr);
        let crc = crc32_simple(&[b"IHDR".as_slice(), ihdr.as_slice()].concat());
        fake_png.extend_from_slice(&crc.to_be_bytes());
        assert!(decode_png(&fake_png).is_err());
    }

    #[test]
    fn r2_malformed_png_requests_dib_fallback_with_error_context() {
        let outcome = decode_snapshot_payload(
            RawClipboardPayload::Png {
                bytes: b"not a real png".to_vec(),
                has_fallback: true,
            },
            0,
        );
        match outcome {
            DecodeClipboardOutcome::NeedsFallback {
                next_stage,
                prior_error,
            } => {
                assert_eq!(next_stage, 1);
                assert!(!prior_error.is_empty());
            }
            other => panic!("expected NeedsFallback, got {other:?}"),
        }
    }

    #[test]
    fn decodes_v2_bitfields_and_respects_v5_profile_cs_type() {
        // BITMAPV2INFOHEADER (52 bytes) with BI_BITFIELDS
        let mut v2 = vec![0u8; 52 + 4];
        v2[0..4].copy_from_slice(&52u32.to_le_bytes());
        v2[4..8].copy_from_slice(&1i32.to_le_bytes());
        v2[8..12].copy_from_slice(&(-1i32).to_le_bytes());
        v2[12..14].copy_from_slice(&1u16.to_le_bytes());
        v2[14..16].copy_from_slice(&32u16.to_le_bytes());
        v2[16..20].copy_from_slice(&BI_BITFIELDS.to_le_bytes());
        v2[40..44].copy_from_slice(&0x00FF0000u32.to_le_bytes());
        v2[44..48].copy_from_slice(&0x0000FF00u32.to_le_bytes());
        v2[48..52].copy_from_slice(&0x000000FFu32.to_le_bytes());
        v2[52..56].copy_from_slice(&0x00112233u32.to_le_bytes());
        let img = decode_dib(&v2).expect("decode BITMAPV2INFOHEADER");
        assert!(matches!(img.pixels, Pixels::Rgb(ref p) if p == &[0x11, 0x22, 0x33]));

        // BITMAPV5HEADER with LCS_sRGB should ignore garbage bV5ProfileData/Size
        let mut srgb = make_dibv5_32(1, -1, BI_RGB, 0, &[0x00445566]);
        srgb[56..60].copy_from_slice(&0x7352_4742u32.to_le_bytes()); // LCS_sRGB
        srgb[112..116].copy_from_slice(&124u32.to_le_bytes());
        srgb[116..120].copy_from_slice(&4u32.to_le_bytes());
        let img_srgb = decode_dib(&srgb).expect("LCS_sRGB ignores profile offset");
        assert!(matches!(img_srgb.pixels, Pixels::Rgb(ref p) if p == &[0x44, 0x55, 0x66]));

        // BITMAPV5HEADER with PROFILE_EMBEDDED skips profile bytes immediately after header
        let mut mbed = vec![0u8; 124 + 8 + 4];
        mbed[0..4].copy_from_slice(&124u32.to_le_bytes());
        mbed[4..8].copy_from_slice(&1i32.to_le_bytes());
        mbed[8..12].copy_from_slice(&(-1i32).to_le_bytes());
        mbed[12..14].copy_from_slice(&1u16.to_le_bytes());
        mbed[14..16].copy_from_slice(&32u16.to_le_bytes());
        mbed[16..20].copy_from_slice(&BI_RGB.to_le_bytes());
        mbed[56..60].copy_from_slice(&0x4D42_4544u32.to_le_bytes()); // PROFILE_EMBEDDED
        mbed[112..116].copy_from_slice(&124u32.to_le_bytes());
        mbed[116..120].copy_from_slice(&8u32.to_le_bytes());
        mbed[132..136].copy_from_slice(&0x00778899u32.to_le_bytes());
        let img_mbed = decode_dib(&mbed).expect("PROFILE_EMBEDDED skips ICC bytes");
        assert!(matches!(img_mbed.pixels, Pixels::Rgb(ref p) if p == &[0x77, 0x88, 0x99]));
    }

    #[test]
    fn decodes_png_with_global_size_trailing_padding() {
        let mut png_bytes = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut png_bytes, 2, 1);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut w = enc.write_header().unwrap();
            w.write_image_data(&[10, 20, 30, 128, 40, 50, 60, 255])
                .unwrap();
        }
        png_bytes.extend_from_slice(&[0u8; 24]);

        let img = decode_png(&png_bytes).expect("decode padded PNG");
        assert_eq!((img.width, img.height), (2, 1));
        match img.pixels {
            Pixels::Rgba(rgba) => {
                assert_eq!(rgba, vec![10, 20, 30, 128, 40, 50, 60, 255]);
            }
            _ => panic!("expected RGBA preserving alpha=128"),
        }
    }

    #[test]
    fn hdrop_round_trips_path() {
        let p = Path::new(r"C:\Temp\photo test.jpg");
        let payload = build_hdrop_payload(p);
        let parsed = parse_hdrop_paths(&payload);
        assert_eq!(parsed, vec![p.to_path_buf()]);
    }

    #[test]
    fn decodes_jpeg_and_bmp_and_rejects_animated_gif() {
        let dir = std::env::temp_dir().join(format!("webpshot_img_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let jpg_path = dir.join("sample.jpg");
        let rgb_img = image::RgbImage::from_fn(8, 6, |x, y| {
            image::Rgb([(x * 30) as u8, (y * 40) as u8, 180])
        });
        rgb_img.save(&jpg_path).expect("save jpg");
        let decoded_jpg = decode_image_file(&jpg_path).expect("decode jpg");
        assert_eq!((decoded_jpg.width, decoded_jpg.height), (8, 6));
        assert!(matches!(decoded_jpg.pixels, Pixels::Rgb(_)));

        let bmp_path = dir.join("sample.bmp");
        rgb_img.save(&bmp_path).expect("save bmp");
        let decoded_bmp = decode_image_file(&bmp_path).expect("decode bmp");
        assert_eq!((decoded_bmp.width, decoded_bmp.height), (8, 6));

        let static_gif = dir.join("static.gif");
        {
            let f = File::create(&static_gif).unwrap();
            let mut enc = image::codecs::gif::GifEncoder::new(f);
            let frame = image::Frame::new(image::RgbaImage::from_pixel(
                4,
                4,
                image::Rgba([255, 0, 0, 255]),
            ));
            enc.encode_frame(frame).unwrap();
        }
        let decoded_gif = decode_image_file(&static_gif).expect("decode static gif");
        assert_eq!((decoded_gif.width, decoded_gif.height), (4, 4));

        let anim_gif = dir.join("anim.gif");
        {
            let f = File::create(&anim_gif).unwrap();
            let mut enc = image::codecs::gif::GifEncoder::new(f);
            let f1 = image::Frame::new(image::RgbaImage::from_pixel(
                4,
                4,
                image::Rgba([255, 0, 0, 255]),
            ));
            let f2 = image::Frame::new(image::RgbaImage::from_pixel(
                4,
                4,
                image::Rgba([0, 0, 255, 255]),
            ));
            enc.encode_frames([f1, f2]).unwrap();
        }
        let err = decode_image_file(&anim_gif).unwrap_err();
        assert!(err.contains("animated GIF"), "unexpected error: {err}");

        let _ = fs::remove_dir_all(&dir);
    }

    fn crc32_simple(bytes: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &b in bytes {
            crc ^= b as u32;
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0xEDB8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }
}
