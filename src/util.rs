use crate::config::APP_NAME;
use std::cmp::Reverse;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use windows_sys::Win32::Foundation::SYSTEMTIME;
use windows_sys::Win32::System::SystemInformation::GetLocalTime;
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

/// Check whether a filename matches WebPShot's generated `YYYYMMDD-HHMMSS-mmm-N.webp` pattern.
pub fn is_generated_webp_name(name: &str) -> bool {
    let Some(stem) = name
        .strip_suffix(".webp")
        .or_else(|| name.strip_suffix(".WEBP"))
        .or_else(|| {
            if name.len() > 5 && name[name.len() - 5..].eq_ignore_ascii_case(".webp") {
                Some(&name[..name.len() - 5])
            } else {
                None
            }
        })
    else {
        return false;
    };

    let mut parts = stem.split('-');
    let (Some(date), Some(time), Some(millis), Some(seq), None) = (
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ) else {
        return false;
    };

    date.len() == 8
        && date.bytes().all(|b| b.is_ascii_digit())
        && time.len() == 6
        && time.bytes().all(|b| b.is_ascii_digit())
        && millis.len() == 3
        && millis.bytes().all(|b| b.is_ascii_digit())
        && !seq.is_empty()
        && seq.bytes().all(|b| b.is_ascii_digit())
}

/// Keep at most `keep` newest WebPShot-generated `.webp` regular files in `dir` and remove older
/// ones. Leaves unrelated files, directories, symlinks, and `protected` untouched.
pub fn prune_staging_dir(dir: &Path, keep: usize, protected: Option<&Path>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let protected_name = protected.and_then(|p| p.file_name().map(|n| n.to_os_string()));

    let mut files: Vec<(SystemTime, String, PathBuf)> = entries
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_ok_and(|ft| ft.is_file()))
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            if !is_generated_webp_name(&name) {
                return None;
            }
            let path = e.path();
            let mtime = e
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            Some((mtime, name, path))
        })
        .collect();

    if files.len() <= keep {
        return;
    }

    // Newest mtime first, breaking equal-timestamp ties by filename descending
    files.sort_by_key(|(mtime, name, _)| (Reverse(*mtime), Reverse(name.clone())));

    for (_, _, old_path) in files.into_iter().skip(keep) {
        if let Some(ref prot) = protected_name
            && old_path.file_name().is_some_and(|n| n == prot)
        {
            continue;
        }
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
    // SAFETY: GetLocalTime writes into a valid mutable SYSTEMTIME pointer.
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
    // SAFETY: Null-terminated UTF-16 pointers remain valid for the duration of ShellExecuteW.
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn recognizes_only_generated_webp_names() {
        assert!(is_generated_webp_name("20261221-153000-042-1.webp"));
        assert!(is_generated_webp_name("20261221-153000-042-12.WEBP"));
        assert!(!is_generated_webp_name("screenshot.webp"));
        assert!(!is_generated_webp_name("20261221-153000-042.webp"));
        assert!(!is_generated_webp_name("20261221-153000-042-1.png"));
        assert!(!is_generated_webp_name("20261221-153000-042-a.webp"));
        assert!(!is_generated_webp_name("20261221-153000-042-1-extra.webp"));
    }

    #[test]
    fn prunes_only_oldest_owned_files_and_protects_unrelated_entries() {
        let id = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("webpshot_prune_test_{}_{}", std::process::id(), id));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // Create 25 generated files with equal mtimes (tie-breaker sorts by name descending)
        let mut generated = Vec::new();
        for i in 1..=25u32 {
            let name = format!("20261221-1200{:02}-000-1.webp", i);
            let p = dir.join(&name);
            fs::write(&p, b"webp").unwrap();
            generated.push(p);
        }

        // Unrelated entries that must never be touched
        let unrelated_webp = dir.join("my-custom-photo.webp");
        let unrelated_txt = dir.join("notes.txt");
        let decoy_dir = dir.join("20261221-110000-000-1.webp");
        fs::write(&unrelated_webp, b"keep").unwrap();
        fs::write(&unrelated_txt, b"keep").unwrap();
        fs::create_dir_all(&decoy_dir).unwrap();

        // Protect the very oldest generated file (#1) so #1 survives and #2..=#6 are pruned
        prune_staging_dir(&dir, 20, Some(&generated[0]));

        assert!(generated[0].exists(), "protected oldest file must survive");
        for p in &generated[1..5] {
            assert!(!p.exists(), "expected {} to be pruned", p.display());
        }
        // Keep newest 20 (#6..=#25) + protected #1 = 21 total generated files
        for p in &generated[5..] {
            assert!(p.exists(), "expected {} to remain", p.display());
        }
        assert!(unrelated_webp.exists());
        assert!(unrelated_txt.exists());
        assert!(decoy_dir.is_dir());

        // Without protection, exact 5 oldest are pruned leaving 20
        prune_staging_dir(&dir, 20, None);
        assert!(!generated[0].exists());
        let remaining_gen = generated.iter().filter(|p| p.exists()).count();
        assert_eq!(remaining_gen, 20);

        let _ = fs::remove_dir_all(&dir);
    }
}
