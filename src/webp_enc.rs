use libwebp_sys as webp;
use std::ffi::{c_int, c_void};
use std::mem::MaybeUninit;

/// WebP bitstream maximum dimension per axis (14-bit width/height minus 1).
pub const MAX_WEBP_DIM: u32 = 16_383;

/// Maximum raw clipboard payload or image file byte budget (128 MiB).
/// Covers multi-monitor 32-bit uncompressed DIBs (e.g. dual 4K ~66 MiB) while rejecting
/// runaway allocations from corrupt or hostile clipboard headers.
pub const MAX_RAW_INPUT_BYTES: usize = 128 * 1024 * 1024;

/// Maximum decoded RGB/RGBA buffer byte budget (256 MiB).
/// Supports 4K (~33 MiB RGBA), dual/triple 4K (~100 MiB RGBA), and 8K (~132 MiB RGBA)
/// while leaving headroom for concurrent lossless + lossy libwebp encoder scratch buffers.
pub const MAX_DECODED_BYTES: usize = 256 * 1024 * 1024;

#[derive(Debug, Clone)]
pub enum Pixels {
    /// Tightly packed 24-bit RGB (3 * width * height).
    Rgb(Vec<u8>),
    /// Tightly packed 32-bit RGBA (4 * width * height).
    Rgba(Vec<u8>),
}

impl Pixels {
    pub fn bytes_per_pixel(&self) -> usize {
        match self {
            Pixels::Rgb(_) => 3,
            Pixels::Rgba(_) => 4,
        }
    }

    pub fn as_slice(&self) -> &[u8] {
        match self {
            Pixels::Rgb(v) | Pixels::Rgba(v) => v,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ImageData {
    pub width: u32,
    pub height: u32,
    pub pixels: Pixels,
}

#[derive(Debug, Clone)]
pub struct EncodedWebp {
    pub bytes: Vec<u8>,
    pub used_lossless: bool,
}

/// Shared output dimension and decoded-buffer budget check (1..=16,383 per axis, checked arithmetic).
pub fn validate_image_dimensions(
    width: u32,
    height: u32,
    bytes_per_pixel: usize,
) -> Result<usize, String> {
    if width == 0 || height == 0 {
        return Err("Image has zero dimensions".to_string());
    }
    if width > MAX_WEBP_DIM || height > MAX_WEBP_DIM {
        return Err(format!(
            "Image dimensions ({width}x{height}) exceed WebP limit of {MAX_WEBP_DIM} px per side"
        ));
    }
    let row_bytes = (width as usize)
        .checked_mul(bytes_per_pixel)
        .ok_or_else(|| "Image row stride overflow".to_string())?;
    if c_int::try_from(row_bytes).is_err() {
        return Err("Image row stride exceeds encoder limit".to_string());
    }
    let total_bytes = row_bytes
        .checked_mul(height as usize)
        .ok_or_else(|| "Image buffer size overflow".to_string())?;
    if total_bytes > MAX_DECODED_BYTES {
        return Err(format!(
            "Decoded image ({width}x{height}, {} MiB) exceeds {} MiB memory budget",
            total_bytes / (1024 * 1024),
            MAX_DECODED_BYTES / (1024 * 1024)
        ));
    }
    Ok(total_bytes)
}

pub fn validate_image_data(img: &ImageData) -> Result<usize, String> {
    let expected = validate_image_dimensions(img.width, img.height, img.pixels.bytes_per_pixel())?;
    let actual = img.pixels.as_slice().len();
    if actual < expected {
        return Err(format!(
            "Truncated image buffer: expected {expected} bytes, got {actual}"
        ));
    }
    Ok(expected)
}

/// Choose the smaller encoded WebP result, preferring lossless on ties and falling back if one branch fails.
pub fn select_best_encode(
    lossless: Result<Vec<u8>, String>,
    lossy: Result<Vec<u8>, String>,
) -> Result<EncodedWebp, String> {
    match (lossless, lossy) {
        (Ok(ll), Ok(ls)) => {
            if ll.len() <= ls.len() {
                Ok(EncodedWebp {
                    bytes: ll,
                    used_lossless: true,
                })
            } else {
                Ok(EncodedWebp {
                    bytes: ls,
                    used_lossless: false,
                })
            }
        }
        (Ok(ll), Err(_)) => Ok(EncodedWebp {
            bytes: ll,
            used_lossless: true,
        }),
        (Err(_), Ok(ls)) => Ok(EncodedWebp {
            bytes: ls,
            used_lossless: false,
        }),
        (Err(e1), Err(e2)) => Err(format!("WebP encode failed: {e1}; {e2}")),
    }
}

/// Encode both lossless and lossy WebP in parallel (current thread runs lossless while one scoped
/// helper runs lossy) and return whichever is smaller.
pub fn encode_best_webp(
    img: &ImageData,
    lossy_quality: u8,
    effort: u8,
) -> Result<EncodedWebp, String> {
    validate_image_data(img)?;

    let effort = effort.clamp(0, 6) as c_int;
    let lossy_q = lossy_quality.clamp(1, 100) as f32;

    std::thread::scope(|s| {
        let lossy_handle = s.spawn(|| encode_single(img, false, lossy_q, effort));
        let lossless = encode_single(img, true, 75.0, effort);
        let lossy = lossy_handle
            .join()
            .unwrap_or_else(|_| Err("Lossy encoder thread panicked".to_string()));
        select_best_encode(lossless, lossy)
    })
}

/// Encode lossy WebP at the given quality (1..=100) and effort (0..=6).
pub fn encode_lossy_webp(
    img: &ImageData,
    lossy_quality: u8,
    effort: u8,
) -> Result<Vec<u8>, String> {
    validate_image_data(img)?;
    encode_single(
        img,
        false,
        lossy_quality.clamp(1, 100) as f32,
        effort.clamp(0, 6) as c_int,
    )
}

/// Encode lossless WebP at the given effort (0..=6).
pub fn encode_lossless_webp(img: &ImageData, effort: u8) -> Result<Vec<u8>, String> {
    validate_image_data(img)?;
    // For lossless WebP, `quality` controls LZ77/Huffman search effort (0..=100).
    // Map effort 0..=6 onto a fast-to-thorough lossless search quality so preview is snappy
    // while final high-effort encode (effort 6) squeezes maximum lossless savings.
    let ll_quality = match effort.clamp(0, 6) {
        0 => 0.0,
        1 => 25.0,
        2 => 45.0,
        3 => 60.0,
        4 => 75.0,
        5 => 90.0,
        _ => 100.0,
    };
    encode_single(img, true, ll_quality, effort.clamp(0, 6) as c_int)
}

/// Decode a WebP bitstream into tightly packed 32-bit BGRA pixels (native Windows GDI DIB layout).
pub fn decode_webp_bgra(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    if bytes.is_empty() {
        return Err("Empty WebP buffer".to_string());
    }
    let mut w: c_int = 0;
    let mut h: c_int = 0;
    // SAFETY: `bytes` is a valid slice; `w` and `h` are valid out-pointers.
    let ok = unsafe { webp::WebPGetInfo(bytes.as_ptr(), bytes.len(), &mut w, &mut h) };
    if ok == 0 || w <= 0 || h <= 0 {
        return Err("Invalid WebP header".to_string());
    }
    let width = w as u32;
    let height = h as u32;
    let total_bytes = validate_image_dimensions(width, height, 4)?;
    let stride = c_int::try_from((width as usize) * 4)
        .map_err(|_| "Decoded BGRA stride exceeds c_int".to_string())?;

    let mut out = vec![0u8; total_bytes];
    // SAFETY: `out` has exact length `height * stride` validated above.
    let ptr = unsafe {
        webp::WebPDecodeBGRAInto(
            bytes.as_ptr(),
            bytes.len(),
            out.as_mut_ptr(),
            out.len(),
            stride,
        )
    };
    if ptr.is_null() {
        return Err("WebPDecodeBGRAInto failed".to_string());
    }
    Ok((width, height, out))
}

/// Compute target dimensions for a percentage scale (e.g. 100, 75, 50, 25).
pub fn scaled_dimensions(width: u32, height: u32, scale_percent: u8) -> (u32, u32) {
    let pct = scale_percent.clamp(1, 100) as u64;
    if pct >= 100 {
        return (width, height);
    }
    let new_w = ((width as u64 * pct + 50) / 100).max(1) as u32;
    let new_h = ((height as u64 * pct + 50) / 100).max(1) as u32;
    (new_w, new_h)
}

/// Resize an `ImageData` by percentage using high-quality Lanczos3 downscaling.
pub fn resize_image(img: &ImageData, scale_percent: u8) -> Result<ImageData, String> {
    validate_image_data(img)?;
    let (new_w, new_h) = scaled_dimensions(img.width, img.height, scale_percent);
    if new_w == img.width && new_h == img.height {
        return Ok(img.clone());
    }
    validate_image_dimensions(new_w, new_h, img.pixels.bytes_per_pixel())?;

    match &img.pixels {
        Pixels::Rgb(buf) => {
            let src = image::RgbImage::from_raw(img.width, img.height, buf.clone())
                .ok_or_else(|| "Invalid RGB buffer dimensions for resize".to_string())?;
            let resized =
                image::imageops::resize(&src, new_w, new_h, image::imageops::FilterType::Lanczos3);
            Ok(ImageData {
                width: new_w,
                height: new_h,
                pixels: Pixels::Rgb(resized.into_raw()),
            })
        }
        Pixels::Rgba(buf) => {
            let src = image::RgbaImage::from_raw(img.width, img.height, buf.clone())
                .ok_or_else(|| "Invalid RGBA buffer dimensions for resize".to_string())?;
            let resized =
                image::imageops::resize(&src, new_w, new_h, image::imageops::FilterType::Lanczos3);
            Ok(ImageData {
                width: new_w,
                height: new_h,
                pixels: Pixels::Rgba(resized.into_raw()),
            })
        }
    }
}

/// Convert `ImageData` (RGB or RGBA) to tightly packed 32-bit BGRA for GDI display,
/// compositing transparent pixels over a dark checkerboard when alpha is present.
pub fn image_to_display_bgra(img: &ImageData) -> Vec<u8> {
    let pixel_count = (img.width as usize) * (img.height as usize);
    let mut out = vec![0u8; pixel_count * 4];
    match &img.pixels {
        Pixels::Rgb(rgb) => {
            for (dst, src) in out.chunks_exact_mut(4).zip(rgb.chunks_exact(3)) {
                dst[0] = src[2];
                dst[1] = src[1];
                dst[2] = src[0];
                dst[3] = 255;
            }
        }
        Pixels::Rgba(rgba) => {
            for (dst, src) in out.chunks_exact_mut(4).zip(rgba.chunks_exact(4)) {
                dst[0] = src[2];
                dst[1] = src[1];
                dst[2] = src[0];
                dst[3] = src[3];
            }
            composite_checkerboard_bgra(&mut out, img.width, img.height);
        }
    }
    out
}

/// Alpha-blend any non-opaque BGRA pixels onto a subtle dark checkerboard for GDI display.
pub fn composite_checkerboard_bgra(bgra: &mut [u8], width: u32, height: u32) {
    let w = width as usize;
    let h = height as usize;
    if bgra.len() < w * h * 4 {
        return;
    }
    // Fast check: skip work entirely if every pixel is opaque (common for screen captures).
    if bgra.chunks_exact(4).all(|px| px[3] == 255) {
        return;
    }
    for y in 0..h {
        let cy = (y >> 3) & 1;
        let row = &mut bgra[y * w * 4..(y + 1) * w * 4];
        for x in 0..w {
            let px = &mut row[x * 4..x * 4 + 4];
            let a = px[3] as u32;
            if a == 255 {
                continue;
            }
            let bg: u32 = if ((x >> 3) & 1) ^ cy == 0 { 42 } else { 56 };
            let inv = 255 - a;
            px[0] = ((px[0] as u32 * a + bg * inv + 127) / 255) as u8;
            px[1] = ((px[1] as u32 * a + bg * inv + 127) / 255) as u8;
            px[2] = ((px[2] as u32 * a + bg * inv + 127) / 255) as u8;
            px[3] = 255;
        }
    }
}

fn encode_single(
    img: &ImageData,
    lossless: bool,
    quality: f32,
    method: c_int,
) -> Result<Vec<u8>, String> {
    let expected_len = validate_image_data(img)?;
    let bpp = img.pixels.bytes_per_pixel();
    let stride = c_int::try_from((img.width as usize) * bpp)
        .map_err(|_| "Image row stride exceeds c_int".to_string())?;
    debug_assert!(img.pixels.as_slice().len() >= expected_len);

    // SAFETY: Dimensions, stride, and backing slice length were validated above; `PictureGuard`
    // guarantees `WebPPictureFree` runs on every exit path, and `out` outlives `WebPEncode`.
    unsafe {
        let mut config = MaybeUninit::<webp::WebPConfig>::uninit();
        if webp::WebPConfigInitInternal(
            config.as_mut_ptr(),
            webp::WebPPreset::WEBP_PRESET_DEFAULT,
            quality,
            webp::WEBP_ENCODER_ABI_VERSION as c_int,
        ) == 0
        {
            return Err("WebPConfigInitInternal failed".to_string());
        }
        let mut config = config.assume_init();
        config.lossless = i32::from(lossless);
        config.quality = quality;
        config.method = method;
        config.thread_level = 1; // allow multi-threaded entropy coding inside libwebp

        if webp::WebPValidateConfig(&config) == 0 {
            return Err("Invalid WebPConfig".to_string());
        }

        let mut picture = MaybeUninit::<webp::WebPPicture>::uninit();
        if webp::WebPPictureInitInternal(
            picture.as_mut_ptr(),
            webp::WEBP_ENCODER_ABI_VERSION as c_int,
        ) == 0
        {
            return Err("WebPPictureInitInternal failed".to_string());
        }
        let mut picture = picture.assume_init();
        picture.width = img.width as c_int;
        picture.height = img.height as c_int;
        picture.use_argb = i32::from(lossless);

        struct PictureGuard<'a>(&'a mut webp::WebPPicture);
        impl Drop for PictureGuard<'_> {
            fn drop(&mut self) {
                unsafe {
                    webp::WebPPictureFree(self.0);
                }
            }
        }
        let guard = PictureGuard(&mut picture);

        let imported = match &img.pixels {
            Pixels::Rgb(buf) => webp::WebPPictureImportRGB(guard.0, buf.as_ptr(), stride),
            Pixels::Rgba(buf) => webp::WebPPictureImportRGBA(guard.0, buf.as_ptr(), stride),
        };
        if imported == 0 {
            return Err("WebPPictureImport failed".to_string());
        }

        let mut out: Vec<u8> = Vec::with_capacity(64 * 1024);
        guard.0.writer = Some(vec_writer);
        guard.0.custom_ptr = (&mut out as *mut Vec<u8>).cast::<c_void>();

        let ok = webp::WebPEncode(&config, guard.0);
        if ok == 0 {
            return Err(format!("WebPEncode error code {:?}", guard.0.error_code));
        }

        Ok(out)
    }
}

unsafe extern "C" fn vec_writer(
    data: *const u8,
    data_size: usize,
    picture: *const webp::WebPPicture,
) -> c_int {
    if picture.is_null() {
        return 0;
    }
    if data_size == 0 {
        return 1;
    }
    if data.is_null() {
        return 0;
    }
    // SAFETY: `custom_ptr` points to the live `Vec<u8>` owned by `encode_single` on this stack.
    // `try_reserve` ensures OOM fails `WebPEncode` cleanly rather than aborting across C FFI.
    unsafe {
        let out = &mut *((*picture).custom_ptr as *mut Vec<u8>);
        if out.try_reserve(data_size).is_err() {
            return 0;
        }
        out.extend_from_slice(std::slice::from_raw_parts(data, data_size));
    }
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_dimension_boundaries_and_budget() {
        assert!(validate_image_dimensions(0, 10, 3).is_err());
        assert!(validate_image_dimensions(10, 0, 3).is_err());
        assert!(validate_image_dimensions(MAX_WEBP_DIM, 1, 4).is_ok());
        assert!(validate_image_dimensions(1, MAX_WEBP_DIM, 4).is_ok());
        assert!(validate_image_dimensions(MAX_WEBP_DIM + 1, 1, 4).is_err());
        assert!(validate_image_dimensions(1, MAX_WEBP_DIM + 1, 4).is_err());
        // Normal 4K fits comfortably
        assert_eq!(
            validate_image_dimensions(3840, 2160, 4).unwrap(),
            3840 * 2160 * 4
        );
        // 16383x16383 RGBA (~1 GiB) exceeds 256 MiB decoded budget
        assert!(validate_image_dimensions(MAX_WEBP_DIM, MAX_WEBP_DIM, 4).is_err());
    }

    #[test]
    fn select_best_encode_handles_ties_and_failures() {
        // Tie prefers lossless
        let tie = select_best_encode(Ok(vec![1, 2, 3]), Ok(vec![4, 5, 6])).unwrap();
        assert!(tie.used_lossless);
        assert_eq!(tie.bytes, vec![1, 2, 3]);

        // Lossy smaller wins
        let lossy = select_best_encode(Ok(vec![1, 2, 3, 4]), Ok(vec![9, 9])).unwrap();
        assert!(!lossy.used_lossless);

        // Fallback when either branch fails
        let ll_only = select_best_encode(Ok(vec![1]), Err("lossy err".into())).unwrap();
        assert!(ll_only.used_lossless);
        let ls_only = select_best_encode(Err("lossless err".into()), Ok(vec![2])).unwrap();
        assert!(!ls_only.used_lossless);

        // Both fail -> error
        assert!(select_best_encode(Err("a".into()), Err("b".into())).is_err());
    }

    #[test]
    fn encodes_solid_ui_as_lossless_and_roundtrips() {
        let w = 128u32;
        let h = 96u32;
        let mut rgb = vec![0u8; (w * h * 3) as usize];
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 3) as usize;
                if y < 32 {
                    rgb[i..i + 3].copy_from_slice(&[32, 111, 235]);
                } else {
                    rgb[i..i + 3].copy_from_slice(&[245, 247, 250]);
                }
            }
        }
        let img = ImageData {
            width: w,
            height: h,
            pixels: Pixels::Rgb(rgb.clone()),
        };
        let encoded = encode_best_webp(&img, 90, 1).expect("encode");
        assert_eq!(&encoded.bytes[0..4], b"RIFF");
        assert_eq!(&encoded.bytes[8..12], b"WEBP");
        assert!(encoded.used_lossless);

        unsafe {
            let mut dw = 0;
            let mut dh = 0;
            let decoded = webp::WebPDecodeRGB(
                encoded.bytes.as_ptr(),
                encoded.bytes.len(),
                &mut dw,
                &mut dh,
            );
            assert!(!decoded.is_null());
            assert_eq!(dw as u32, w);
            assert_eq!(dh as u32, h);
            let slice = std::slice::from_raw_parts(decoded, (w * h * 3) as usize);
            assert_eq!(slice, rgb.as_slice());
            webp::WebPFree(decoded.cast());
        }
    }

    #[test]
    fn encodes_rgba_with_zero_and_partial_alpha() {
        let img = ImageData {
            width: 2,
            height: 1,
            pixels: Pixels::Rgba(vec![255, 0, 0, 0, 10, 20, 30, 128]),
        };
        let encoded = encode_best_webp(&img, 90, 1).expect("encode rgba");
        assert_eq!(&encoded.bytes[0..4], b"RIFF");
        assert_eq!(&encoded.bytes[8..12], b"WEBP");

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
            assert_eq!((dw, dh), (2, 1));
            let slice = std::slice::from_raw_parts(decoded, 8);
            assert_eq!(slice[3], 0, "fully transparent pixel must retain alpha=0");
            assert!(
                (slice[7] as i32 - 128).abs() <= 2,
                "partial alpha must be preserved, got {}",
                slice[7]
            );
            webp::WebPFree(decoded.cast());
        }
    }

    #[test]
    fn rejects_truncated_pixel_buffer() {
        let img = ImageData {
            width: 10,
            height: 10,
            pixels: Pixels::Rgb(vec![0u8; 10]),
        };
        assert!(encode_best_webp(&img, 90, 1).is_err());
    }

    #[test]
    fn encode_lossy_lossless_and_decode_bgra_roundtrip() {
        let w = 32u32;
        let h = 24u32;
        let mut rgb = vec![0u8; (w * h * 3) as usize];
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 3) as usize;
                rgb[i] = (x * 7) as u8;
                rgb[i + 1] = (y * 10) as u8;
                rgb[i + 2] = 180;
            }
        }
        let img = ImageData {
            width: w,
            height: h,
            pixels: Pixels::Rgb(rgb),
        };

        let ll = encode_lossless_webp(&img, 4).expect("lossless");
        let (dw, dh, bgra) = decode_webp_bgra(&ll).expect("decode lossless bgra");
        assert_eq!((dw, dh), (w, h));
        assert_eq!(bgra.len(), (w * h * 4) as usize);
        // Pixel (0, 0) was RGB(0, 0, 180) -> BGRA(180, 0, 0, 255)
        assert_eq!(&bgra[0..4], &[180, 0, 0, 255]);

        let ls_hi = encode_lossy_webp(&img, 90, 6).expect("lossy q90");
        let ls_lo = encode_lossy_webp(&img, 30, 6).expect("lossy q30");
        assert!(ls_lo.len() <= ls_hi.len());
        let (dw2, dh2, bgra2) = decode_webp_bgra(&ls_lo).expect("decode lossy bgra");
        assert_eq!((dw2, dh2), (w, h));
        assert_eq!(bgra2.len(), (w * h * 4) as usize);
    }

    #[test]
    fn scaled_dimensions_and_resize_preserve_format() {
        assert_eq!(scaled_dimensions(1920, 1080, 100), (1920, 1080));
        assert_eq!(scaled_dimensions(1920, 1080, 75), (1440, 810));
        assert_eq!(scaled_dimensions(1920, 1080, 50), (960, 540));
        assert_eq!(scaled_dimensions(1920, 1080, 25), (480, 270));
        assert_eq!(scaled_dimensions(2, 2, 25), (1, 1));

        let img = ImageData {
            width: 40,
            height: 20,
            pixels: Pixels::Rgba([10u8, 20, 30, 128].repeat(40 * 20)),
        };
        let half = resize_image(&img, 50).expect("resize 50%");
        assert_eq!((half.width, half.height), (20, 10));
        assert!(matches!(half.pixels, Pixels::Rgba(_)));
        assert_eq!(half.pixels.as_slice().len(), 20 * 10 * 4);
    }
}
