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
}
