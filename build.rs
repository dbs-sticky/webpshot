use std::env;
use std::fs::{self, File};
use std::io::BufWriter;
use std::path::PathBuf;

fn render_manifest(ver_dot: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <assemblyIdentity version="{ver_dot}" processorArchitecture="*" name="WebPShot" type="win32"/>
  <description>WebPShot - Screen capture and clipboard to WebP</description>
  <dependency>
    <dependentAssembly>
      <assemblyIdentity type="win32" name="Microsoft.Windows.Common-Controls" version="6.0.0.0" processorArchitecture="*" publicKeyToken="6595b64144ccf1df" language="*"/>
    </dependentAssembly>
  </dependency>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness>
    </windowsSettings>
  </application>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <supportedOS Id="{{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}}"/>
    </application>
  </compatibility>
</assembly>
"#
    )
}

/// Signed distance to an axis-aligned rounded box centered at (cx, cy) with half-size (hx, hy) and corner radius r.
fn sd_rounded_box(x: f32, y: f32, cx: f32, cy: f32, hx: f32, hy: f32, r: f32) -> f32 {
    let px = (x - cx).abs() - (hx - r);
    let py = (y - cy).abs() - (hy - r);
    let outside = (px.max(0.0).powi(2) + py.max(0.0).powi(2)).sqrt();
    let inside = px.max(py).min(0.0);
    outside + inside - r
}

fn alpha_over(dst: [f32; 4], src: [f32; 4]) -> [f32; 4] {
    let sa = src[3];
    let da = dst[3];
    let out_a = sa + da * (1.0 - sa);
    if out_a <= 1e-6 {
        return [0.0; 4];
    }
    let r = (src[0] * sa + dst[0] * da * (1.0 - sa)) / out_a;
    let g = (src[1] * sa + dst[1] * da * (1.0 - sa)) / out_a;
    let b = (src[2] * sa + dst[2] * da * (1.0 - sa)) / out_a;
    [r, g, b, out_a]
}

/// Evaluate icon color at normalized coordinates u, v in [0, 1].
fn sample_icon(u: f32, v: f32, auto_badge: bool) -> [f32; 4] {
    let mut color = [0.0f32; 4];

    // Rounded blue square background (subtle top-to-bottom Windows 11 style gradient)
    let bg_sd = sd_rounded_box(u, v, 0.5, 0.5, 0.46, 0.46, 0.20);
    if bg_sd <= 0.0 {
        let t = v.clamp(0.0, 1.0);
        let r = (46.0 * (1.0 - t) + 22.0 * t) / 255.0;
        let g = (134.0 * (1.0 - t) + 92.0 * t) / 255.0;
        let b = (252.0 * (1.0 - t) + 222.0 * t) / 255.0;
        color = [r, g, b, 1.0];
    }

    // Crisp white viewfinder corners
    let a = 0.22f32;
    let b = 0.78f32;
    let arm = 0.22f32;
    let half_t = 0.044f32;

    let in_bracket =
        // Top-left
        (u >= a - half_t && u <= a + arm && (v - a).abs() <= half_t)
        || ((u - a).abs() <= half_t && v >= a - half_t && v <= a + arm)
        // Top-right
        || (u >= b - arm && u <= b + half_t && (v - a).abs() <= half_t)
        || ((u - b).abs() <= half_t && v >= a - half_t && v <= a + arm)
        // Bottom-left
        || (u >= a - half_t && u <= a + arm && (v - b).abs() <= half_t)
        || ((u - a).abs() <= half_t && v >= b - arm && v <= b + half_t)
        // Bottom-right
        || (u >= b - arm && u <= b + half_t && (v - b).abs() <= half_t)
        || ((u - b).abs() <= half_t && v >= b - arm && v <= b + half_t);

    if in_bracket {
        color = alpha_over(color, [1.0, 1.0, 1.0, 1.0]);
    }

    // Optional bright emerald status dot in bottom-right corner when auto-convert is ON
    if auto_badge {
        let cx = 0.76f32;
        let cy = 0.76f32;
        let dist = ((u - cx).powi(2) + (v - cy).powi(2)).sqrt();
        if dist <= 0.23 {
            // Dark cutout ring for contrast
            color = alpha_over(color, [12.0 / 255.0, 26.0 / 255.0, 56.0 / 255.0, 1.0]);
        }
        if dist <= 0.165 {
            color = alpha_over(color, [34.0 / 255.0, 211.0 / 255.0, 108.0 / 255.0, 1.0]);
        }
    }

    color
}

fn render_png(size: u32, auto_badge: bool) -> Vec<u8> {
    let mut rgba = vec![0u8; (size * size * 4) as usize];
    let samples = 4u32;
    let inv_n = 1.0 / (samples * samples) as f32;

    for y in 0..size {
        for x in 0..size {
            let mut acc = [0.0f32; 4];
            for sy in 0..samples {
                for sx in 0..samples {
                    let u = (x as f32 + (sx as f32 + 0.5) / samples as f32) / size as f32;
                    let v = (y as f32 + (sy as f32 + 0.5) / samples as f32) / size as f32;
                    let c = sample_icon(u, v, auto_badge);
                    // Premultiply before averaging for clean anti-aliased edges
                    acc[0] += c[0] * c[3];
                    acc[1] += c[1] * c[3];
                    acc[2] += c[2] * c[3];
                    acc[3] += c[3];
                }
            }
            let a = (acc[3] * inv_n).clamp(0.0, 1.0);
            let (r, g, b) = if a > 1e-6 {
                (
                    (acc[0] * inv_n / a).clamp(0.0, 1.0),
                    (acc[1] * inv_n / a).clamp(0.0, 1.0),
                    (acc[2] * inv_n / a).clamp(0.0, 1.0),
                )
            } else {
                (0.0, 0.0, 0.0)
            };
            let idx = ((y * size + x) * 4) as usize;
            rgba[idx] = (r * 255.0 + 0.5) as u8;
            rgba[idx + 1] = (g * 255.0 + 0.5) as u8;
            rgba[idx + 2] = (b * 255.0 + 0.5) as u8;
            rgba[idx + 3] = (a * 255.0 + 0.5) as u8;
        }
    }

    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, size, size);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().expect("png header");
        writer.write_image_data(&rgba).expect("png write");
    }
    out
}

fn write_ico(path: &PathBuf, auto_badge: bool) {
    let sizes: &[u32] = &[16, 24, 32, 48, 64, 256];
    let images: Vec<(u32, Vec<u8>)> = sizes
        .iter()
        .map(|&s| (s, render_png(s, auto_badge)))
        .collect();

    let mut buf = Vec::new();
    // ICONDIR header: reserved=0, type=1 (icon), count
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes());
    buf.extend_from_slice(&(images.len() as u16).to_le_bytes());

    let mut offset = 6u32 + (images.len() as u32) * 16;
    for (size, data) in &images {
        let dim = if *size >= 256 { 0u8 } else { *size as u8 };
        buf.push(dim); // width
        buf.push(dim); // height
        buf.push(0); // color count
        buf.push(0); // reserved
        buf.extend_from_slice(&1u16.to_le_bytes()); // color planes
        buf.extend_from_slice(&32u16.to_le_bytes()); // bits per pixel
        buf.extend_from_slice(&(data.len() as u32).to_le_bytes());
        buf.extend_from_slice(&offset.to_le_bytes());
        offset += data.len() as u32;
    }

    for (_, data) in &images {
        buf.extend_from_slice(data);
    }

    let file = File::create(path).expect("create ico");
    let mut writer = BufWriter::new(file);
    std::io::Write::write_all(&mut writer, &buf).expect("write ico");
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=CARGO_PKG_VERSION");

    let major = env::var("CARGO_PKG_VERSION_MAJOR").expect("CARGO_PKG_VERSION_MAJOR");
    let minor = env::var("CARGO_PKG_VERSION_MINOR").expect("CARGO_PKG_VERSION_MINOR");
    let patch = env::var("CARGO_PKG_VERSION_PATCH").expect("CARGO_PKG_VERSION_PATCH");
    let ver_dot = format!("{major}.{minor}.{patch}.0");
    let ver_comma = format!("{major},{minor},{patch},0");

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let app_ico = out_dir.join("app.ico");
    let app_auto_ico = out_dir.join("app_auto.ico");
    let manifest = out_dir.join("webpshot.manifest");
    let rc_file = out_dir.join("webpshot.rc");

    write_ico(&app_ico, false);
    write_ico(&app_auto_ico, true);
    fs::write(&manifest, render_manifest(&ver_dot)).expect("write manifest");

    let rc = format!(
        r#"1 ICON "{app_ico}"
2 ICON "{app_auto_ico}"
1 24 "{manifest}"

1 VERSIONINFO
FILEVERSION {ver_comma}
PRODUCTVERSION {ver_comma}
FILEFLAGSMASK 0x3fL
FILEFLAGS 0x0L
FILEOS 0x40004L
FILETYPE 0x1L
FILESUBTYPE 0x0L
BEGIN
    BLOCK "StringFileInfo"
    BEGIN
        BLOCK "040904B0"
        BEGIN
            VALUE "CompanyName", "WebPShot"
            VALUE "FileDescription", "WebPShot - Screen capture and clipboard to WebP"
            VALUE "FileVersion", "{ver_dot}"
            VALUE "InternalName", "webpshot"
            VALUE "OriginalFilename", "webpshot.exe"
            VALUE "ProductName", "WebPShot"
            VALUE "ProductVersion", "{ver_dot}"
        END
    END
    BLOCK "VarFileInfo"
    BEGIN
        VALUE "Translation", 0x0409, 1200
    END
END
"#,
        app_ico = app_ico.to_string_lossy().replace('\\', "/"),
        app_auto_ico = app_auto_ico.to_string_lossy().replace('\\', "/"),
        manifest = manifest.to_string_lossy().replace('\\', "/"),
    );

    fs::write(&rc_file, rc).expect("write rc");
    embed_resource::compile(&rc_file, embed_resource::NONE)
        .manifest_required()
        .expect("compile Windows resources");
}
