# WebPShot

Created to solve a very specific pain point I was experiencing on Windows. I keep my journal and notes in Markdown (Logseq, Tine, Obsidian, etc.) and frequently paste screenshots, but the Windows Snipping Tool — and most alternatives — don't support `.webp` well (if at all). I wanted a lightweight Windows utility that lets me grab a quick snip, preview and dial in the smallest acceptable compression, and paste it straight in as `.webp`. There's also a keyboard shortcut (plus an optional auto-convert toggle) to convert an image already on the clipboard — or a copied PNG/JPG/BMP/static GIF file — into `.webp`.

![WebPShot interactive preview and compression window](assets/preview-window.webp)

A tiny, native Windows 11 system-tray utility (written in Rust + Win32 with statically linked `libwebp`) for capturing screen regions or windows — or converting images already on your clipboard — directly into compact `.webp` files ready to paste anywhere.

![WebPShot Windows 11 system tray menu](assets/tray-menu.webp)

## Download

Grab the latest standalone `webpshot.exe` from the [Releases](https://github.com/dbs-sticky/webpshot/releases/latest) page.

- **Single self-contained executable (~1.9 MB)** — no installer, no Python/runtime, no external DLLs.
- Because the binary is unsigned, Windows SmartScreen may prompt *"Windows protected your PC"* on first run: click **More info → Run anyway**.

## Features

- **Interactive Preview & Compression Window (on screen captures & manual clipboard convert):**
  - Live **Quality slider (`1`–`100`)** and **Lossless** toggle showing the **actual compressed WebP pixels** in real time alongside **dual horizontal size comparison bars** (top red bar anchored to 100% lossless vs. bottom green/blue/amber bar for current output size — auto-picking whichever is smaller on open).
  - **Scale pills (`100%` / `75%` / `50%` / `25%`, keys `1`–`4`)** with high-quality Lanczos3 downscaling so large or HiDPI screenshots shrink dramatically against the 100% lossless baseline.
  - **Two-pass high-effort encoding:** encodes at fast effort (`webp_effort = 1`) while dragging the slider for instant feedback, then automatically refines in the background at high effort (`final_webp_effort = 6`) once settled so **Accept (`Enter`)** copies the smallest possible file.
  - **Visual inspection shortcuts:** Hold **`Space`** (or the **Original** button) to flash the uncompressed image; **double-click**, press **`Z`**, or **mouse wheel** to zoom and click-drag to pan; `←`/`→` adjust quality (`Shift` for ±5), `L` toggles Lossless, `Enter` accepts, and `Esc` cancels without touching the clipboard.
  - Toggle **"Preview before copying"** anytime from the tray menu (or `preview_after_capture` in `config.toml`); **"Auto-convert clipboard images"** always stays instant and silent.
- **Region, window-hover & full-monitor capture (`Ctrl+Alt+W` or left-click the tray icon):**
  - Freezes all monitors with a smooth dimmed overlay and DPI-aware dimension badge.
  - **Hover over any window and click once** (or press `Enter`/`Space`) to snap its exact visible DWM bounds (excluding invisible Windows 11 shadow borders).
  - **Click and drag** to crop any free rectangle.
  - Press **`F`** to capture the **full monitor** currently under the cursor.
  - `Esc` or right-click cancels.
- **5-second delayed capture:** Choose **Capture in 5s** from the tray menu to open dropdown menus or hover tooltips before the screen freezes.
- **Clipboard image → WebP (`Ctrl+Alt+V`):**
  - Copy any image bitmap (Windows Snipping Tool `Win+Shift+S`, browser *Copy image*, etc.) **or** copy a single `.png`, `.jpg`/`.jpeg`, `.bmp`, or static `.gif` file in File Explorer (`Ctrl+C`), then press `Ctrl+Alt+V` to preview, compress, and replace it on the clipboard with a `.webp` file (preserving transparency for RGBA images, respecting JPEG EXIF orientation, and skipping animated GIFs so animations are never flattened).
  - Optional **"Auto-convert clipboard images"** toggle in the tray menu (adds a green dot to the tray icon while active) to convert copied image bitmaps automatically without opening the preview window (leaves File Explorer file copies untouched).
- **Smallest-size WebP encoding:** When preview is disabled (or during auto-convert), encodes lossless and lossy (`q90`) **in parallel** on two threads and keeps whichever is smaller.
- **Paste-first workflow:** Stages files in `%TEMP%\WebPShot\` (automatically pruning older files beyond the newest 20) and places the `.webp` file on the clipboard (`CF_HDROP`) so pasting into note apps, Discord, Slack, Explorer, or email imports the WebP directly.
- **Ultra-lean native Win11 integration:** `PerMonitorV2` DPI awareness, dark-mode context menu and preview window, boot-time tray recovery, single-instance lock, optional **Start with Windows**, ~1.5 MB private idle memory, and zero idle CPU wakeups.

## Configuration

Right-click the tray icon and choose **Edit settings...** to open `%APPDATA%\WebPShot\config.toml` (settings reload automatically when you reopen the tray menu or click **Reload settings**):

```toml
hotkey = "ctrl+alt+w"
clipboard_hotkey = "ctrl+alt+v"
lossy_quality = 90
webp_effort = 1
final_webp_effort = 6
preview_after_capture = true
auto_convert_clipboard = false
notifications = true
notification_sound = false
```

- Set a hotkey to `""` to disable it.
- `webp_effort` (default `1`) is used for live slider dragging, auto-convert, and instant mode when preview is off. `final_webp_effort` (default `6`) is used for the background high-effort final pass in the preview window before copying.

## Building from source

Requires the Rust MSVC toolchain (`x86_64-pc-windows-msvc`) and Visual Studio C++ Build Tools on Windows:

```powershell
cargo test
cargo build --release
```

The standalone binary is produced at `target\release\webpshot.exe` (with the MSVC runtime statically linked via `.cargo\config.toml`).
