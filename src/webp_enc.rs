use libwebp_sys as webp;
use std::ffi::{c_int, c_void};
use std::mem::MaybeUninit;

#[derive(Debug, Clone)]
pub enum Pixels {
    /// Tightly packed 24-bit RGB (3 * width * height).
    Rgb(Vec<u8>),
    /// Tightly packed 32-bit RGBA (4 * width * height).
    Rgba(Vec<u8>),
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

/// Encode both lossless and lossy WebP in parallel and return whichever is smaller.
pub fn encode_best_webp(
    img: &ImageData,
    lossy_quality: u8,
    effort: u8,
) -> Result<EncodedWebp, String> {
    if img.width == 0 || img.height == 0 {
        return Err("Image has zero dimensions".to_string());
    }
    if img.width > 16383 || img.height > 16383 {
        return Err(format!(
            "Image too large for WebP ({}x{}, max 16383)",
            img.width, img.height
        ));
    }

    let effort = effort.clamp(0, 6) as c_int;
    let lossy_q = lossy_quality.clamp(1, 100) as f32;

    std::thread::scope(|s| {
        let lossless_handle = s.spawn(|| encode_single(img, true, 75.0, effort));
        let lossy_handle = s.spawn(|| encode_single(img, false, lossy_q, effort));

        let lossless = lossless_handle
            .join()
            .map_err(|_| "Lossless encoder thread panicked".to_string())?;
        let lossy = lossy_handle
            .join()
            .map_err(|_| "Lossy encoder thread panicked".to_string())?;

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
    })
}

fn encode_single(
    img: &ImageData,
    lossless: bool,
    quality: f32,
    method: c_int,
) -> Result<Vec<u8>, String> {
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
        config.lossless = if lossless { 1 } else { 0 };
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
        picture.use_argb = if lossless { 1 } else { 0 };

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
            Pixels::Rgb(buf) => webp::WebPPictureImportRGB(
                guard.0,
                buf.as_ptr(),
                (img.width * 3) as c_int,
            ),
            Pixels::Rgba(buf) => webp::WebPPictureImportRGBA(
                guard.0,
                buf.as_ptr(),
                (img.width * 4) as c_int,
            ),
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
    if data.is_null() || picture.is_null() {
        return 0;
    }
    unsafe {
        let out = &mut *((*picture).custom_ptr as *mut Vec<u8>);
        out.extend_from_slice(std::slice::from_raw_parts(data, data_size));
    }
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_solid_ui_as_lossless_and_roundtrips() {
        // Flat UI-like block: lossless WebP should beat lossy q90 easily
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
        let encoded = encode_best_webp(&img, 90, 4).expect("encode");
        assert_eq!(&encoded.bytes[0..4], b"RIFF");
        assert_eq!(&encoded.bytes[8..12], b"WEBP");
        assert!(encoded.used_lossless);

        // Verify libwebp decodes back to exact dimensions and pixels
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
    fn encodes_rgba_with_transparency() {
        let w = 32u32;
        let h = 32u32;
        let mut rgba = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                rgba[i] = (x * 8) as u8;
                rgba[i + 1] = (y * 8) as u8;
                rgba[i + 2] = 200;
                rgba[i + 3] = if x < 16 { 128 } else { 255 };
            }
        }
        let img = ImageData {
            width: w,
            height: h,
            pixels: Pixels::Rgba(rgba),
        };
        let encoded = encode_best_webp(&img, 90, 4).expect("encode rgba");
        assert_eq!(&encoded.bytes[0..4], b"RIFF");
        assert_eq!(&encoded.bytes[8..12], b"WEBP");
    }
}
