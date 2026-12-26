use crate::config::APP_NAME;
use crate::util::to_wide;
use std::env;
use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_BINARY, REG_OPTION_NON_VOLATILE,
    REG_SZ, REG_VALUE_TYPE, RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW,
    RegQueryValueExW, RegSetValueExW,
};

const RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const STARTUP_APPROVED_SUBKEY: &str =
    r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";

/// Standard 12-byte Windows StartupApproved blob indicating an enabled startup entry.
const STARTUP_APPROVED_ENABLED: [u8; 12] = [0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];

pub fn startup_command() -> Option<String> {
    let exe = env::current_exe().ok()?;
    Some(format!("\"{}\"", exe.display()))
}

/// Interpret Windows `Explorer\StartupApproved\Run` binary data:
/// - Absent or empty means approved (enabled).
/// - Even first byte (`0x00`, `0x02`, `0x06`, ...) means enabled; odd (`0x01`, `0x03`, `0x07`, ...)
///   means disabled in Task Manager / Windows Settings.
pub fn is_startup_approved_bytes(bytes: &[u8]) -> bool {
    bytes.first().is_none_or(|&b| (b & 1) == 0)
}

fn has_matching_run_entry() -> bool {
    let Some(expected) = startup_command() else {
        return false;
    };
    let subkey = to_wide(RUN_SUBKEY);
    let value_name = to_wide(APP_NAME);
    let mut hkey: HKEY = std::ptr::null_mut();

    // SAFETY: Null-terminated UTF-16 registry names; opened key is always closed on exit.
    unsafe {
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            KEY_QUERY_VALUE,
            &mut hkey,
        ) != ERROR_SUCCESS
        {
            return false;
        }

        let mut ty: REG_VALUE_TYPE = 0;
        let mut size: u32 = 0;
        let rc = RegQueryValueExW(
            hkey,
            value_name.as_ptr(),
            std::ptr::null_mut(),
            &mut ty,
            std::ptr::null_mut(),
            &mut size,
        );
        if rc != ERROR_SUCCESS || ty != REG_SZ || size < 2 {
            RegCloseKey(hkey);
            return false;
        }

        let mut buf = vec![0u16; (size as usize).div_ceil(2)];
        let rc = RegQueryValueExW(
            hkey,
            value_name.as_ptr(),
            std::ptr::null_mut(),
            &mut ty,
            buf.as_mut_ptr() as *mut u8,
            &mut size,
        );
        RegCloseKey(hkey);

        if rc != ERROR_SUCCESS {
            return false;
        }

        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let existing = String::from_utf16_lossy(&buf[..len]);
        existing.trim().eq_ignore_ascii_case(expected.trim())
    }
}

fn is_startup_approved() -> bool {
    let subkey = to_wide(STARTUP_APPROVED_SUBKEY);
    let value_name = to_wide(APP_NAME);
    let mut hkey: HKEY = std::ptr::null_mut();

    // SAFETY: Read-only query on HKCU StartupApproved\Run; closed on all return paths.
    unsafe {
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            KEY_QUERY_VALUE,
            &mut hkey,
        ) != ERROR_SUCCESS
        {
            return true;
        }

        let mut ty: REG_VALUE_TYPE = 0;
        let mut size: u32 = 0;
        let rc = RegQueryValueExW(
            hkey,
            value_name.as_ptr(),
            std::ptr::null_mut(),
            &mut ty,
            std::ptr::null_mut(),
            &mut size,
        );
        if rc != ERROR_SUCCESS || ty != REG_BINARY || size == 0 {
            RegCloseKey(hkey);
            return true;
        }

        let mut buf = vec![0u8; size as usize];
        let rc = RegQueryValueExW(
            hkey,
            value_name.as_ptr(),
            std::ptr::null_mut(),
            &mut ty,
            buf.as_mut_ptr(),
            &mut size,
        );
        RegCloseKey(hkey);

        if rc != ERROR_SUCCESS {
            return true;
        }
        is_startup_approved_bytes(&buf[..size as usize])
    }
}

/// If Windows Task Manager / Settings previously disabled WebPShot in `StartupApproved\Run`,
/// reset it to enabled so re-enabling startup from the tray actually takes effect.
fn ensure_startup_approved() {
    if is_startup_approved() {
        return;
    }
    let subkey = to_wide(STARTUP_APPROVED_SUBKEY);
    let value_name = to_wide(APP_NAME);
    let mut hkey: HKEY = std::ptr::null_mut();

    // SAFETY: Writes the standard 12-byte enabled StartupApproved value; closes key before return.
    unsafe {
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            KEY_SET_VALUE,
            &mut hkey,
        ) != ERROR_SUCCESS
        {
            return;
        }
        let _ = RegSetValueExW(
            hkey,
            value_name.as_ptr(),
            0,
            REG_BINARY,
            STARTUP_APPROVED_ENABLED.as_ptr(),
            STARTUP_APPROVED_ENABLED.len() as u32,
        );
        RegCloseKey(hkey);
    }
}

pub fn is_enabled() -> bool {
    has_matching_run_entry() && is_startup_approved()
}

pub fn set_enabled(enabled: bool) -> Result<(), String> {
    let subkey = to_wide(RUN_SUBKEY);
    let value_name = to_wide(APP_NAME);
    let mut hkey: HKEY = std::ptr::null_mut();

    // SAFETY: Creates/opens HKCU\...\Run and sets or deletes our value; always closes `hkey`.
    unsafe {
        if enabled {
            let rc = RegCreateKeyExW(
                HKEY_CURRENT_USER,
                subkey.as_ptr(),
                0,
                std::ptr::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                std::ptr::null(),
                &mut hkey,
                std::ptr::null_mut(),
            );
            if rc != ERROR_SUCCESS {
                return Err(format!(
                    "Could not open or create Run registry key (error {rc})"
                ));
            }

            let res = (|| {
                let cmd =
                    startup_command().ok_or_else(|| "Could not resolve exe path".to_string())?;
                let wide = to_wide(&cmd);
                let byte_len = (wide.len() * std::mem::size_of::<u16>()) as u32;
                let rc = RegSetValueExW(
                    hkey,
                    value_name.as_ptr(),
                    0,
                    REG_SZ,
                    wide.as_ptr() as *const u8,
                    byte_len,
                );
                if rc == ERROR_SUCCESS {
                    Ok(())
                } else {
                    Err(format!("RegSetValueExW failed (error {rc})"))
                }
            })();

            RegCloseKey(hkey);
            if res.is_ok() {
                ensure_startup_approved();
            }
            res
        } else {
            let rc = RegOpenKeyExW(
                HKEY_CURRENT_USER,
                subkey.as_ptr(),
                0,
                KEY_SET_VALUE,
                &mut hkey,
            );
            if rc == ERROR_FILE_NOT_FOUND {
                return Ok(());
            }
            if rc != ERROR_SUCCESS {
                return Err(format!("Could not open Run registry key (error {rc})"));
            }

            let rc = RegDeleteValueW(hkey, value_name.as_ptr());
            RegCloseKey(hkey);
            if rc == ERROR_SUCCESS || rc == ERROR_FILE_NOT_FOUND {
                Ok(())
            } else {
                Err(format!("RegDeleteValueW failed (error {rc})"))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_approved_bytes_distinguish_enabled_and_disabled() {
        assert!(is_startup_approved_bytes(&[]));
        assert!(is_startup_approved_bytes(&STARTUP_APPROVED_ENABLED));
        assert!(is_startup_approved_bytes(&[
            0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0
        ]));
        assert!(is_startup_approved_bytes(&[
            0x06, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0
        ]));

        // Task Manager / Settings disable writes odd leading byte (0x03 or 0x01 or 0x07) + FILETIME
        assert!(!is_startup_approved_bytes(&[
            0x03, 0, 0, 0, 0x12, 0x34, 0x56, 0x78, 0x9A, 0xBC, 0xDE, 0x01
        ]));
        assert!(!is_startup_approved_bytes(&[
            0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0
        ]));
        assert!(!is_startup_approved_bytes(&[0x07]));
    }
}
