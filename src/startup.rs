use crate::config::APP_NAME;
use crate::util::to_wide;
use std::env;
use windows_sys::Win32::Foundation::ERROR_SUCCESS;
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SZ, REG_VALUE_TYPE, RegCloseKey,
    RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};

const RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

pub fn startup_command() -> Option<String> {
    let exe = env::current_exe().ok()?;
    Some(format!("\"{}\"", exe.display()))
}

pub fn is_enabled() -> bool {
    let Some(expected) = startup_command() else {
        return false;
    };
    let subkey = to_wide(RUN_SUBKEY);
    let value_name = to_wide(APP_NAME);
    let mut hkey: HKEY = std::ptr::null_mut();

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

pub fn set_enabled(enabled: bool) -> Result<(), String> {
    let subkey = to_wide(RUN_SUBKEY);
    let value_name = to_wide(APP_NAME);
    let mut hkey: HKEY = std::ptr::null_mut();

    unsafe {
        let rc = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            KEY_SET_VALUE,
            &mut hkey,
        );
        if rc != ERROR_SUCCESS {
            return Err(format!("Could not open Run registry key (error {rc})"));
        }

        let res = if enabled {
            let cmd = startup_command().ok_or_else(|| "Could not resolve exe path".to_string())?;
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
        } else {
            let _ = RegDeleteValueW(hkey, value_name.as_ptr());
            Ok(())
        };

        RegCloseKey(hkey);
        res
    }
}
