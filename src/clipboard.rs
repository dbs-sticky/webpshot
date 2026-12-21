use crate::util::to_wide;
use crate::webp_enc::{ImageData, Pixels};
use image::{AnimationDecoder, DynamicImage, ImageDecoder, ImageReader};
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;
use windows_sys::Win32::Foundation::{GlobalFree, HWND};
use windows_sys::Win32::Graphics::Gdi::{
    BI_BITFIELDS, BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, DeleteDC,
    GetDIBits, GetObjectW, HBITMAP, CreateCompatibleDC,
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

pub fn png_clipboard_format() -> u32 {
    let name = to_wide("PNG");
    unsafe { RegisterClipboardFormatW(name.as_ptr()) }
}

fn preferred_drop_effect_format() -> u32 {
    let name = to_wide("Preferred DropEffect");
    unsafe { RegisterClipboardFormatW(name.as_ptr()) }
}

pub fn sequence_number() -> u32 {
    unsafe { GetClipboardSequenceNumber() }
}

/// Fast non-locking check for whether the clipboard currently holds an image (excluding file drops).
pub fn has_convertible_image(exclude_file_drops: bool) -> bool {
    let png_fmt = png_clipboard_format();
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
        unsafe {
            CloseClipboard();
        }
    }
}

fn open_clipboard_with_retry(owner: HWND) -> Result<ClipboardGuard, String> {
    for _ in 0..20 {
        if unsafe { OpenClipboard(owner) != 0 } {
            return Ok(ClipboardGuard);
        }
        thread::sleep(Duration::from_millis(35));
    }
    Err("Clipboard is busy".to_string())
}

fn put_items(owner: HWND, items: &[(u32, &[u8])]) -> Result<u32, String> {
    let _guard = open_clipboard_with_retry(owner)?;
    unsafe {
        if EmptyClipboard() == 0 {
            return Err("EmptyClipboard failed".to_string());
        }
        for &(fmt, payload) in items {
            let hmem = GlobalAlloc(GMEM_MOVEABLE, payload.len());
            if hmem.is_null() {
                return Err("GlobalAlloc failed".to_string());
            }
            let ptr = GlobalLock(hmem);
            if ptr.is_null() {
                GlobalFree(hmem);
                return Err("GlobalLock failed".to_string());
            }
            std::ptr::copy_nonoverlapping(payload.as_ptr(), ptr.cast::<u8>(), payload.len());
            GlobalUnlock(hmem);
            if SetClipboardData(fmt, hmem).is_null() {
                GlobalFree(hmem);
                return Err("SetClipboardData failed".to_string());
            }
        }
    }
    drop(_guard);
    Ok(sequence_number())
}

/// Put a single file onto the clipboard as CF_HDROP + DROPEFFECT_COPY.
pub fn copy_file(owner: HWND, path: &Path) -> Result<u32, String> {
    let hdrop = build_hdrop_payload(path);
    let drop_effect = 1u32.to_le_bytes();
    let drop_fmt = preferred_drop_effect_format();
    put_items(owner, &[(CF_HDROP, &hdrop), (drop_fmt, &drop_effect)])
}

fn build_hdrop_payload(path: &Path) -> Vec<u8> {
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

/// Read an image currently on the Windows clipboard (`PNG`, `CF_DIBV5`, `CF_DIB`, or `CF_BITMAP`).
/// When `allow_file_drop` is true (manual trigger), also accepts a single copied `.png`, `.jpg`/`.jpeg`,
/// `.bmp`, or static `.gif` file from File Explorer (`CF_HDROP`).
pub fn read_image(owner: HWND, allow_file_drop: bool) -> Result<Option<ImageData>, String> {
    let png_fmt = png_clipboard_format();
    let hdrop_bytes: Option<Vec<u8>>;

    {
        let _guard = open_clipboard_with_retry(owner)?;

        // 1. Prefer registered "PNG" format (preserves exact alpha from Snipping Tool / browsers)
        if png_fmt != 0 {
            if let Some(bytes) = read_global_bytes(png_fmt) {
                if let Ok(img) = decode_png(&bytes) {
                    return Ok(Some(img));
                }
            }
        }

        // 2. CF_DIBV5 (preserves alpha masks when present)
        if let Some(bytes) = read_global_bytes(CF_DIBV5) {
            if let Ok(img) = decode_dib(&bytes) {
                return Ok(Some(img));
            }
        }

        // 3. CF_DIB
        if let Some(bytes) = read_global_bytes(CF_DIB) {
            if let Ok(img) = decode_dib(&bytes) {
                return Ok(Some(img));
            }
        }

        // 4. CF_BITMAP fallback via GDI GetDIBits (handles paletted / 16-bit / exotic formats)
        unsafe {
            let hbmp = GetClipboardData(CF_BITMAP) as HBITMAP;
            if !hbmp.is_null() {
                if let Some(img) = read_hbitmap(hbmp) {
                    return Ok(Some(img));
                }
            }
        }

        // 5. Capture raw CF_HDROP bytes (decoded from disk after CloseClipboard so clipboard isn't held during file I/O)
        hdrop_bytes = if allow_file_drop {
            read_global_bytes(CF_HDROP)
        } else {
            None
        };
    }

    if let Some(raw) = hdrop_bytes {
        let paths = parse_hdrop_paths(&raw);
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
            return decode_image_file(&image_paths[0]).map(Some);
        } else if image_paths.len() > 1 {
            return Err("Select a single image file to convert.".to_string());
        } else if has_webp {
            return Err("Clipboard already contains a WebP file.".to_string());
        }
    }

    Ok(None)
}

fn parse_hdrop_paths(data: &[u8]) -> Vec<PathBuf> {
    if data.len() < 20 {
        return Vec::new();
    }
    let p_files = u32::from_le_bytes(data[0..4].try_into().unwrap()) as usize;
    let f_wide = u32::from_le_bytes(data[16..20].try_into().unwrap()) != 0;
    if p_files >= data.len() {
        return Vec::new();
    }
    let tail = &data[p_files..];

    let mut out = Vec::new();
    if f_wide {
        let mut units = Vec::with_capacity(tail.len() / 2);
        for pair in tail.chunks_exact(2) {
            units.push(u16::from_le_bytes([pair[0], pair[1]]));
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

fn decode_image_file(path: &Path) -> Result<ImageData, String> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase());

    // Special-case GIF so animated GIFs aren't silently flattened to a single frame
    if ext.as_deref() == Some("gif") {
        let file = File::open(path).map_err(|e| format!("Could not open GIF: {e}"))?;
        let decoder = image::codecs::gif::GifDecoder::new(BufReader::new(file))
            .map_err(|e| format!("Invalid GIF: {e}"))?;
        let mut frames = decoder.into_frames();
        let first = frames
            .next()
            .ok_or_else(|| "GIF contains no frames".to_string())?
            .map_err(|e| format!("Could not decode GIF frame: {e}"))?;
        if frames.next().is_some() {
            return Err(
                "Skipped animated GIF (WebPShot only converts static images).".to_string(),
            );
        }
        let buf = first.into_buffer();
        let (w, h) = buf.dimensions();
        let pixels = compact_rgba_if_opaque(buf.as_raw());
        return Ok(ImageData {
            width: w,
            height: h,
            pixels,
        });
    }

    let reader = ImageReader::open(path)
        .map_err(|e| format!("Could not open image file: {e}"))?
        .with_guessed_format()
        .map_err(|e| format!("Could not detect image format: {e}"))?;
    let mut decoder = reader
        .into_decoder()
        .map_err(|e| format!("Unsupported image file: {e}"))?;
    let orientation = decoder.orientation().ok();
    let mut dyn_img = DynamicImage::from_decoder(decoder)
        .map_err(|e| format!("Could not decode image file: {e}"))?;
    if let Some(ori) = orientation {
        dyn_img.apply_orientation(ori);
    }

    let w = dyn_img.width();
    let h = dyn_img.height();
    let pixels = if dyn_img.color().has_alpha() {
        let rgba = dyn_img.into_rgba8();
        compact_rgba_if_opaque(rgba.as_raw())
    } else {
        Pixels::Rgb(dyn_img.into_rgb8().into_raw())
    };

    Ok(ImageData {
        width: w,
        height: h,
        pixels,
    })
}

fn read_global_bytes(fmt: u32) -> Option<Vec<u8>> {
    unsafe {
        let handle = GetClipboardData(fmt);
        if handle.is_null() {
            return None;
        }
        let size = GlobalSize(handle);
        if size == 0 {
            return None;
        }
        let ptr = GlobalLock(handle);
        if ptr.is_null() {
            return None;
        }
        let bytes = std::slice::from_raw_parts(ptr.cast::<u8>(), size).to_vec();
        GlobalUnlock(handle);
        Some(bytes)
    }
}

fn decode_png(data: &[u8]) -> Result<ImageData, String> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(data));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder
        .read_info()
        .map_err(|e| format!("PNG decode header failed: {e}"))?;
    let buf_size = reader
        .output_buffer_size()
        .ok_or_else(|| "PNG output buffer size overflow".to_string())?;
    let mut buf = vec![0u8; buf_size];
    let info = reader
        .next_frame(&mut buf)
        .map_err(|e| format!("PNG decode frame failed: {e}"))?;
    let bytes = &buf[..info.buffer_size()];
    let w = info.width;
    let h = info.height;

    let pixels = match info.color_type {
        png::ColorType::Rgb => Pixels::Rgb(bytes.to_vec()),
        png::ColorType::Rgba => compact_rgba_if_opaque(bytes),
        png::ColorType::Grayscale => {
            let mut rgb = Vec::with_capacity((w * h * 3) as usize);
            for &g in bytes {
                rgb.extend_from_slice(&[g, g, g]);
            }
            Pixels::Rgb(rgb)
        }
        png::ColorType::GrayscaleAlpha => {
            let mut rgba = Vec::with_capacity((w * h * 4) as usize);
            for chunk in bytes.chunks_exact(2) {
                let g = chunk[0];
                let a = chunk[1];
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

fn decode_dib(data: &[u8]) -> Result<ImageData, String> {
    if data.len() < 40 {
        return Err("DIB too small".to_string());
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

    if width <= 0 || height_raw == 0 {
        return Err("Invalid DIB dimensions".to_string());
    }
    let w = width as u32;
    let top_down = height_raw < 0;
    let h = height_raw.unsigned_abs();

    let mut pixel_offset = bi_size + clr_used * 4;
    let (mut r_mask, mut g_mask, mut b_mask, mut a_mask) =
        (0x00FF0000u32, 0x0000FF00u32, 0x000000FFu32, 0x00000000u32);

    if compression == BI_BITFIELDS {
        if bi_size == 40 {
            if data.len() < 52 {
                return Err("Truncated BITFIELDS masks".to_string());
            }
            r_mask = u32::from_le_bytes(data[40..44].try_into().unwrap());
            g_mask = u32::from_le_bytes(data[44..48].try_into().unwrap());
            b_mask = u32::from_le_bytes(data[48..52].try_into().unwrap());
            pixel_offset += 12;
        } else if bi_size >= 56 {
            r_mask = u32::from_le_bytes(data[40..44].try_into().unwrap());
            g_mask = u32::from_le_bytes(data[44..48].try_into().unwrap());
            b_mask = u32::from_le_bytes(data[48..52].try_into().unwrap());
            a_mask = u32::from_le_bytes(data[52..56].try_into().unwrap());
        }
    } else if compression == BI_RGB && bi_size >= 56 {
        // BITMAPV4/V5 with BI_RGB can still specify an alpha mask
        a_mask = u32::from_le_bytes(data[52..56].try_into().unwrap());
        if a_mask == 0 && bit_count == 32 && bi_size >= 108 {
            // Some apps leave bV5AlphaMask = 0 even with 32bpp RGBA; we probe alpha below
            a_mask = 0xFF000000;
        }
    }

    // Handle BITMAPV5HEADER embedded ICC profile placed immediately after header
    if bi_size >= 124 {
        let profile_data = u32::from_le_bytes(data[112..116].try_into().unwrap()) as usize;
        let profile_size = u32::from_le_bytes(data[116..120].try_into().unwrap()) as usize;
        if profile_data == bi_size && profile_size > 0 && pixel_offset + profile_size <= data.len()
        {
            pixel_offset += profile_size;
        }
    }

    if pixel_offset >= data.len() {
        return Err("DIB pixel offset out of bounds".to_string());
    }
    let src = &data[pixel_offset..];

    match (bit_count, compression) {
        (24, BI_RGB) => {
            let stride = ((w as usize * 3) + 3) & !3;
            if src.len() < stride * h as usize {
                return Err("Truncated 24-bit DIB".to_string());
            }
            let mut rgb = vec![0u8; (w * h * 3) as usize];
            for y in 0..h as usize {
                let src_y = if top_down { y } else { h as usize - 1 - y };
                let row = &src[src_y * stride..src_y * stride + w as usize * 3];
                let dst_row = &mut rgb[y * w as usize * 3..(y + 1) * w as usize * 3];
                for x in 0..w as usize {
                    dst_row[x * 3] = row[x * 3 + 2];
                    dst_row[x * 3 + 1] = row[x * 3 + 1];
                    dst_row[x * 3 + 2] = row[x * 3];
                }
            }
            Ok(ImageData {
                width: w,
                height: h,
                pixels: Pixels::Rgb(rgb),
            })
        }
        (32, BI_RGB) | (32, BI_BITFIELDS) => {
            let stride = w as usize * 4;
            if src.len() < stride * h as usize {
                return Err("Truncated 32-bit DIB".to_string());
            }
            let mut rgba = vec![0u8; (w * h * 4) as usize];
            let mut any_nonzero_alpha = false;
            let mut any_nonopaque_alpha = false;

            for y in 0..h as usize {
                let src_y = if top_down { y } else { h as usize - 1 - y };
                let row = &src[src_y * stride..(src_y + 1) * stride];
                let dst_row = &mut rgba[y * stride..(y + 1) * stride];
                for x in 0..w as usize {
                    let px = u32::from_le_bytes(row[x * 4..x * 4 + 4].try_into().unwrap());
                    let r = extract_channel(px, r_mask);
                    let g = extract_channel(px, g_mask);
                    let b = extract_channel(px, b_mask);
                    let a = if a_mask != 0 {
                        extract_channel(px, a_mask)
                    } else {
                        255
                    };
                    if a != 0 {
                        any_nonzero_alpha = true;
                    }
                    if a != 255 {
                        any_nonopaque_alpha = true;
                    }
                    dst_row[x * 4] = r;
                    dst_row[x * 4 + 1] = g;
                    dst_row[x * 4 + 2] = b;
                    dst_row[x * 4 + 3] = a;
                }
            }

            // If all alpha bytes are 0 (uninitialized GDI alpha) or all 255, treat as opaque RGB
            let pixels = if a_mask != 0 && any_nonzero_alpha && any_nonopaque_alpha {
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

fn read_hbitmap(hbmp: HBITMAP) -> Option<ImageData> {
    unsafe {
        let mut bm: BITMAP = std::mem::zeroed();
        if GetObjectW(
            hbmp as *mut _,
            std::mem::size_of::<BITMAP>() as i32,
            (&mut bm as *mut BITMAP).cast(),
        ) == 0
        {
            return None;
        }
        if bm.bmWidth <= 0 || bm.bmHeight <= 0 {
            return None;
        }
        let w = bm.bmWidth as u32;
        let h = bm.bmHeight as u32;

        let hdc = CreateCompatibleDC(std::ptr::null_mut());
        if hdc.is_null() {
            return None;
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

        let mut bgra = vec![0u8; (w * h * 4) as usize];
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
        if lines == 0 {
            return None;
        }

        let mut rgb = Vec::with_capacity((w * h * 3) as usize);
        for px in bgra.chunks_exact(4) {
            rgb.push(px[2]);
            rgb.push(px[1]);
            rgb.push(px[0]);
        }
        Some(ImageData {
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
    let max_val = mask >> shift;
    let v = (px & mask) >> shift;
    if max_val == 255 {
        v as u8
    } else if max_val > 0 {
        ((v * 255 + max_val / 2) / max_val) as u8
    } else {
        0
    }
}

fn compact_rgba_if_opaque(rgba: &[u8]) -> Pixels {
    let has_transparency = rgba.chunks_exact(4).any(|px| px[3] < 255);
    if has_transparency {
        Pixels::Rgba(rgba.to_vec())
    } else {
        rgba_to_rgb(rgba)
    }
}

fn rgba_to_rgb(rgba: &[u8]) -> Pixels {
    let mut rgb = Vec::with_capacity((rgba.len() / 4) * 3);
    for px in rgba.chunks_exact(4) {
        rgb.push(px[0]);
        rgb.push(px[1]);
        rgb.push(px[2]);
    }
    Pixels::Rgb(rgb)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hdrop_payload_structure() {
        let p = Path::new(r"C:\Temp\test.webp");
        let payload = build_hdrop_payload(p);
        assert_eq!(u32::from_le_bytes(payload[0..4].try_into().unwrap()), 20);
        assert_eq!(u32::from_le_bytes(payload[16..20].try_into().unwrap()), 1);
        // Ends with UTF-16 double null (4 zero bytes)
        assert_eq!(&payload[payload.len() - 4..], &[0, 0, 0, 0]);
    }

    #[test]
    fn decodes_bottom_up_24bit_dib() {
        // 2x2 bottom-up 24-bit DIB (row stride padded to 8 bytes)
        let mut dib = vec![0u8; 40 + 16];
        dib[0..4].copy_from_slice(&40u32.to_le_bytes());
        dib[4..8].copy_from_slice(&2i32.to_le_bytes());
        dib[8..12].copy_from_slice(&2i32.to_le_bytes());
        dib[12..14].copy_from_slice(&1u16.to_le_bytes());
        dib[14..16].copy_from_slice(&24u16.to_le_bytes());
        // Bottom row (y=1): blue (B=255,G=0,R=0), green (0,255,0)
        dib[40..46].copy_from_slice(&[255, 0, 0, 0, 255, 0]);
        // Top row (y=0): red (0,0,255), white (255,255,255)
        dib[48..54].copy_from_slice(&[0, 0, 255, 255, 255, 255]);

        let img = decode_dib(&dib).expect("decode 24-bit DIB");
        assert_eq!(img.width, 2);
        assert_eq!(img.height, 2);
        match img.pixels {
            Pixels::Rgb(rgb) => {
                assert_eq!(&rgb[0..3], &[255, 0, 0]); // top-left red
                assert_eq!(&rgb[3..6], &[255, 255, 255]); // top-right white
                assert_eq!(&rgb[6..9], &[0, 0, 255]); // bottom-left blue
                assert_eq!(&rgb[9..12], &[0, 255, 0]); // bottom-right green
            }
            _ => panic!("expected RGB"),
        }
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
        // Windows GlobalSize rounds up heap allocations with trailing zero bytes
        png_bytes.extend_from_slice(&[0u8; 24]);

        let img = decode_png(&png_bytes).expect("decode padded PNG");
        assert_eq!(img.width, 2);
        assert_eq!(img.height, 1);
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
        let dir = std::env::temp_dir().join("webpshot_unit_tests");
        let _ = std::fs::create_dir_all(&dir);

        // 1. JPEG
        let jpg_path = dir.join("sample.jpg");
        let rgb_img = image::RgbImage::from_fn(8, 6, |x, y| {
            image::Rgb([(x * 30) as u8, (y * 40) as u8, 180])
        });
        rgb_img.save(&jpg_path).expect("save jpg");
        let decoded_jpg = decode_image_file(&jpg_path).expect("decode jpg");
        assert_eq!((decoded_jpg.width, decoded_jpg.height), (8, 6));
        assert!(matches!(decoded_jpg.pixels, Pixels::Rgb(_)));

        // 2. BMP
        let bmp_path = dir.join("sample.bmp");
        rgb_img.save(&bmp_path).expect("save bmp");
        let decoded_bmp = decode_image_file(&bmp_path).expect("decode bmp");
        assert_eq!((decoded_bmp.width, decoded_bmp.height), (8, 6));

        // 3. Static 1-frame GIF -> succeeds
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

        // 4. Animated 2-frame GIF -> cleanly skipped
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

        let _ = std::fs::remove_dir_all(&dir);
    }
}
