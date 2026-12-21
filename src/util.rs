use crate::config::APP_NAME;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use windows_sys::Win32::Foundation::SYSTEMTIME;
use windows_sys::Win32::System::SystemInformation::GetLocalTime;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, SetProcessWorkingSetSize};
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

/// Convert a Rust string slice into a null-terminated UTF-16 vector for Win32 W-APIs.
pub fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Copy a Rust string slice into a fixed-size UTF-16 buffer, always null-terminated.
pub fn copy_to_wide_buf<const N: usize>(s: &str, dst: &mut [u16; N]) {
    dst.fill(0);
    if N == 0 {
        return;
    }
    let max_units = N - 1;
    let mut i = 0;
    for ch in s.chars() {
        let mut tmp = [0u16; 2];
        let encoded = ch.encode_utf16(&mut tmp);
        if i + encoded.len() > max_units {
            break;
        }
        for &u in encoded.iter() {
            dst[i] = u;
            i += 1;
        }
    }
    dst[i] = 0;
}

/// Temporary folder used to stage `.webp` files for clipboard file paste (`%TEMP%\WebPShot`).
pub fn staging_dir() -> PathBuf {
    env::temp_dir().join(APP_NAME)
}

/// Keep at most `keep` newest `.webp` files in the staging directory and remove older ones.
pub fn prune_staging_dir(dir: &Path, keep: usize) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(SystemTime, PathBuf)> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("webp"))
        })
        .filter_map(|p| {
            let mtime = fs::metadata(&p)
                .ok()
                .and_then(|m| m.modified().ok())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            Some((mtime, p))
        })
        .collect();

    if files.len() <= keep {
        return;
    }
    files.sort_by(|a, b| b.0.cmp(&a.0));
    for (_, old_path) in files.into_iter().skip(keep) {
        let _ = fs::remove_file(old_path);
    }
}

/// Generate a unique filename: `YYYYMMDD-HHMMSS-mmm-N.webp`.
pub fn unique_webp_path(folder: &Path) -> PathBuf {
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
    unsafe {
        GetLocalTime(&mut st);
    }
    let stem = format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}-{:03}",
        st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond, st.wMilliseconds
    );
    let mut n = 1u32;
    loop {
        let candidate = folder.join(format!("{stem}-{n}.webp"));
        if !candidate.exists() {
            return candidate;
        }
        n += 1;
    }
}

/// Open a file or directory using the Windows shell default handler.
pub fn open_path(path: &Path) {
    let verb = to_wide("open");
    let target = to_wide(&path.to_string_lossy());
    unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            target.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        );
    }
}

/// Hint Windows to trim transient memory pages (e.g. after releasing full-screen screenshot buffers).
pub fn trim_working_set() {
    unsafe {
        let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
}
