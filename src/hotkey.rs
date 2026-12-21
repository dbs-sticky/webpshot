use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, RegisterHotKey, UnregisterHotKey,
    VK_DELETE, VK_END, VK_F1, VK_HOME, VK_INSERT, VK_NEXT, VK_PAUSE, VK_PRIOR, VK_SNAPSHOT,
    VK_SPACE,
};

pub const HOTKEY_ID_CAPTURE: i32 = 1;
pub const HOTKEY_ID_CLIPBOARD: i32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedHotkey {
    pub modifiers: u32,
    pub vk: u32,
}

/// Parse a human-readable hotkey spec like `"ctrl+alt+w"`, `"win+shift+s"`, `"f9"`, `"printscreen"`.
/// Returns `Ok(None)` if the spec is empty (disabled).
pub fn parse_hotkey(spec: &str) -> Result<Option<ParsedHotkey>, String> {
    let cleaned = spec.trim();
    if cleaned.is_empty() {
        return Ok(None);
    }

    let mut mods = MOD_NOREPEAT;
    let mut vk: Option<u32> = None;

    for raw_part in cleaned.split('+') {
        let part = raw_part.trim().to_ascii_lowercase();
        if part.is_empty() {
            continue;
        }
        match part.as_str() {
            "alt" => mods |= MOD_ALT,
            "ctrl" | "control" => mods |= MOD_CONTROL,
            "shift" => mods |= MOD_SHIFT,
            "win" | "super" | "meta" => mods |= MOD_WIN,
            "printscreen" | "prtsc" | "prtscn" | "snapshot" => vk = Some(VK_SNAPSHOT as u32),
            "space" => vk = Some(VK_SPACE as u32),
            "ins" | "insert" => vk = Some(VK_INSERT as u32),
            "del" | "delete" => vk = Some(VK_DELETE as u32),
            "home" => vk = Some(VK_HOME as u32),
            "end" => vk = Some(VK_END as u32),
            "pageup" | "pgup" => vk = Some(VK_PRIOR as u32),
            "pagedown" | "pgdn" => vk = Some(VK_NEXT as u32),
            "pause" => vk = Some(VK_PAUSE as u32),
            other => {
                if other.len() == 1 {
                    let b = other.as_bytes()[0];
                    if b.is_ascii_alphanumeric() {
                        vk = Some(b.to_ascii_uppercase() as u32);
                        continue;
                    }
                }
                if let Some(num) = other.strip_prefix('f') {
                    if let Ok(n) = num.parse::<u32>() {
                        if (1..=24).contains(&n) {
                            vk = Some(VK_F1 as u32 + (n - 1));
                            continue;
                        }
                    }
                }
                return Err(format!("Unknown key '{other}' in hotkey '{spec}'"));
            }
        }
    }

    match vk {
        Some(code) => Ok(Some(ParsedHotkey {
            modifiers: mods,
            vk: code,
        })),
        None => Err(format!("Hotkey '{spec}' needs a main key, e.g. 'ctrl+alt+w'")),
    }
}

/// Format a hotkey spec nicely for UI menus, e.g. `"ctrl+alt+w"` -> `"Ctrl+Alt+W"`.
pub fn format_hotkey_display(spec: &str) -> String {
    let cleaned = spec.trim();
    if cleaned.is_empty() {
        return String::new();
    }
    cleaned
        .split('+')
        .map(|p| {
            let p = p.trim();
            match p.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => "Ctrl".to_string(),
                "alt" => "Alt".to_string(),
                "shift" => "Shift".to_string(),
                "win" | "super" | "meta" => "Win".to_string(),
                "printscreen" | "prtsc" | "prtscn" | "snapshot" => "PrtSc".to_string(),
                other if other.len() == 1 => other.to_ascii_uppercase(),
                other if other.starts_with('f') && other[1..].chars().all(|c| c.is_ascii_digit()) => {
                    other.to_ascii_uppercase()
                }
                other => {
                    let mut chars = other.chars();
                    match chars.next() {
                        Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
                        None => String::new(),
                    }
                }
            }
        })
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("+")
}

/// Register a hotkey on `hwnd`, unregistering any previous binding for `id` first.
pub fn register(hwnd: HWND, id: i32, spec: &str) -> Result<bool, String> {
    unsafe {
        let _ = UnregisterHotKey(hwnd, id);
    }
    match parse_hotkey(spec)? {
        None => Ok(true),
        Some(hk) => {
            let ok = unsafe { RegisterHotKey(hwnd, id, hk.modifiers, hk.vk) != 0 };
            if ok {
                Ok(true)
            } else {
                Err(format!(
                    "Could not register hotkey {} (already in use by another app)",
                    format_hotkey_display(spec)
                ))
            }
        }
    }
}

pub fn unregister_all(hwnd: HWND) {
    unsafe {
        let _ = UnregisterHotKey(hwnd, HOTKEY_ID_CAPTURE);
        let _ = UnregisterHotKey(hwnd, HOTKEY_ID_CLIPBOARD);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_standard_hotkeys() {
        let hk = parse_hotkey("ctrl+alt+w").unwrap().unwrap();
        assert_eq!(hk.modifiers, MOD_NOREPEAT | MOD_CONTROL | MOD_ALT);
        assert_eq!(hk.vk, b'W' as u32);

        let f9 = parse_hotkey("F9").unwrap().unwrap();
        assert_eq!(f9.vk, VK_F1 as u32 + 8);

        let prt = parse_hotkey("printscreen").unwrap().unwrap();
        assert_eq!(prt.vk, VK_SNAPSHOT as u32);

        assert!(parse_hotkey("").unwrap().is_none());
        assert!(parse_hotkey("ctrl+alt").is_err());
    }

    #[test]
    fn formats_display_labels() {
        assert_eq!(format_hotkey_display("ctrl+alt+w"), "Ctrl+Alt+W");
        assert_eq!(format_hotkey_display("win+shift+printscreen"), "Win+Shift+PrtSc");
        assert_eq!(format_hotkey_display("f12"), "F12");
    }
}
