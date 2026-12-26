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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotkeySpecs {
    pub capture: String,
    pub clipboard: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ActiveHotkeys {
    pub capture: Option<(ParsedHotkey, String)>,
    pub clipboard: Option<(ParsedHotkey, String)>,
}

impl ActiveHotkeys {
    pub fn effective_specs(&self) -> HotkeySpecs {
        HotkeySpecs {
            capture: self
                .capture
                .as_ref()
                .map(|(_, s)| s.clone())
                .unwrap_or_default(),
            clipboard: self
                .clipboard
                .as_ref()
                .map(|(_, s)| s.clone())
                .unwrap_or_default(),
        }
    }
}

pub trait HotkeyBackend {
    fn register_key(&mut self, id: i32, hk: ParsedHotkey) -> bool;
    fn unregister_key(&mut self, id: i32);
}

pub struct Win32Hotkeys {
    hwnd: HWND,
}

impl Win32Hotkeys {
    pub fn new(hwnd: HWND) -> Self {
        Self { hwnd }
    }
}

impl HotkeyBackend for Win32Hotkeys {
    fn register_key(&mut self, id: i32, hk: ParsedHotkey) -> bool {
        // SAFETY: `self.hwnd` is a live window created on the calling message thread.
        unsafe { RegisterHotKey(self.hwnd, id, hk.modifiers, hk.vk) != 0 }
    }

    fn unregister_key(&mut self, id: i32) {
        // SAFETY: UnregisterHotKey on an unregistered ID is a safe no-op in Win32.
        unsafe {
            let _ = UnregisterHotKey(self.hwnd, id);
        }
    }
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

    let mut set_vk = |code: u32| -> Result<(), String> {
        if vk.is_some() {
            return Err(format!("Hotkey '{spec}' specifies more than one main key"));
        }
        vk = Some(code);
        Ok(())
    };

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
            "printscreen" | "prtsc" | "prtscn" | "snapshot" => set_vk(VK_SNAPSHOT as u32)?,
            "space" => set_vk(VK_SPACE as u32)?,
            "ins" | "insert" => set_vk(VK_INSERT as u32)?,
            "del" | "delete" => set_vk(VK_DELETE as u32)?,
            "home" => set_vk(VK_HOME as u32)?,
            "end" => set_vk(VK_END as u32)?,
            "pageup" | "pgup" => set_vk(VK_PRIOR as u32)?,
            "pagedown" | "pgdn" => set_vk(VK_NEXT as u32)?,
            "pause" => set_vk(VK_PAUSE as u32)?,
            other => {
                if other.len() == 1 && other.as_bytes()[0].is_ascii_alphanumeric() {
                    set_vk(other.as_bytes()[0].to_ascii_uppercase() as u32)?;
                    continue;
                }
                if let Some(num) = other.strip_prefix('f')
                    && let Ok(n) = num.parse::<u32>()
                    && (1..=24).contains(&n)
                {
                    set_vk(VK_F1 as u32 + (n - 1))?;
                    continue;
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
        None => Err(format!(
            "Hotkey '{spec}' needs a main key, e.g. 'ctrl+alt+w'"
        )),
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
                other
                    if other.starts_with('f') && other[1..].chars().all(|c| c.is_ascii_digit()) =>
                {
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

/// Validate and apply both hotkeys atomically:
/// - Parses and checks conflicts before unregistering anything.
/// - Skips unchanged bindings.
/// - Handles swapping the two shortcuts cleanly.
/// - Rolls back to prior bindings if registration fails, reporting any rollback failure accurately.
pub fn apply_hotkeys(
    backend: &mut impl HotkeyBackend,
    active: &mut ActiveHotkeys,
    capture_spec: &str,
    clipboard_spec: &str,
) -> Result<(), String> {
    let new_cap = parse_hotkey(capture_spec)?;
    let new_clip = parse_hotkey(clipboard_spec)?;

    if let (Some(c1), Some(c2)) = (new_cap, new_clip)
        && c1 == c2
    {
        return Err(format!(
            "Capture and clipboard hotkeys cannot both be {}",
            format_hotkey_display(capture_spec)
        ));
    }

    let old_cap = active.capture.clone();
    let old_clip = active.clipboard.clone();

    let cap_changed = old_cap.as_ref().map(|(k, _)| *k) != new_cap;
    let clip_changed = old_clip.as_ref().map(|(k, _)| *k) != new_clip;

    if !cap_changed && !clip_changed {
        // Keep formatting/spec strings in sync without touching OS registrations
        if let Some((_, spec)) = active.capture.as_mut() {
            *spec = capture_spec.trim().to_string();
        }
        if let Some((_, spec)) = active.clipboard.as_mut() {
            *spec = clipboard_spec.trim().to_string();
        }
        return Ok(());
    }

    // Unregister changed slots first (handles swaps cleanly)
    if cap_changed && old_cap.is_some() {
        backend.unregister_key(HOTKEY_ID_CAPTURE);
        active.capture = None;
    }
    if clip_changed && old_clip.is_some() {
        backend.unregister_key(HOTKEY_ID_CLIPBOARD);
        active.clipboard = None;
    }

    let mut reg_error: Option<String> = None;

    if cap_changed && let Some(hk) = new_cap {
        if backend.register_key(HOTKEY_ID_CAPTURE, hk) {
            active.capture = Some((hk, capture_spec.trim().to_string()));
        } else {
            reg_error = Some(format!(
                "Could not register capture hotkey {} (already in use)",
                format_hotkey_display(capture_spec)
            ));
        }
    }

    if reg_error.is_none()
        && clip_changed
        && let Some(hk) = new_clip
    {
        if backend.register_key(HOTKEY_ID_CLIPBOARD, hk) {
            active.clipboard = Some((hk, clipboard_spec.trim().to_string()));
        } else {
            reg_error = Some(format!(
                "Could not register clipboard hotkey {} (already in use)",
                format_hotkey_display(clipboard_spec)
            ));
        }
    }

    let Some(err) = reg_error else {
        return Ok(());
    };

    // Roll back any newly registered changed slots before restoring old ones
    if cap_changed && active.capture.is_some() {
        backend.unregister_key(HOTKEY_ID_CAPTURE);
        active.capture = None;
    }
    if clip_changed && active.clipboard.is_some() {
        backend.unregister_key(HOTKEY_ID_CLIPBOARD);
        active.clipboard = None;
    }

    let mut rollback_failures = Vec::new();
    if cap_changed && let Some((old_hk, old_spec)) = old_cap {
        if backend.register_key(HOTKEY_ID_CAPTURE, old_hk) {
            active.capture = Some((old_hk, old_spec));
        } else {
            rollback_failures.push(format!("capture {}", format_hotkey_display(&old_spec)));
        }
    }
    if clip_changed && let Some((old_hk, old_spec)) = old_clip {
        if backend.register_key(HOTKEY_ID_CLIPBOARD, old_hk) {
            active.clipboard = Some((old_hk, old_spec));
        } else {
            rollback_failures.push(format!("clipboard {}", format_hotkey_display(&old_spec)));
        }
    }

    if rollback_failures.is_empty() {
        Err(format!("{err}; kept previous hotkeys."))
    } else {
        Err(format!(
            "{err}; rollback also failed for {}.",
            rollback_failures.join(" and ")
        ))
    }
}

pub fn unregister_all(hwnd: HWND) {
    let mut backend = Win32Hotkeys::new(hwnd);
    backend.unregister_key(HOTKEY_ID_CAPTURE);
    backend.unregister_key(HOTKEY_ID_CLIPBOARD);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, HashSet};

    struct FakeHotkeys {
        registered: HashMap<i32, ParsedHotkey>,
        occupied_externally: HashSet<ParsedHotkey>,
        fail_on_restore: HashSet<ParsedHotkey>,
        register_calls: usize,
        unregister_calls: usize,
    }

    impl FakeHotkeys {
        fn new() -> Self {
            Self {
                registered: HashMap::new(),
                occupied_externally: HashSet::new(),
                fail_on_restore: HashSet::new(),
                register_calls: 0,
                unregister_calls: 0,
            }
        }
    }

    impl std::hash::Hash for ParsedHotkey {
        fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
            self.modifiers.hash(state);
            self.vk.hash(state);
        }
    }

    impl HotkeyBackend for FakeHotkeys {
        fn register_key(&mut self, id: i32, hk: ParsedHotkey) -> bool {
            self.register_calls += 1;
            if self.occupied_externally.contains(&hk)
                || self.fail_on_restore.contains(&hk)
                || self.registered.values().any(|&existing| existing == hk)
            {
                return false;
            }
            self.registered.insert(id, hk);
            true
        }

        fn unregister_key(&mut self, id: i32) {
            self.unregister_calls += 1;
            self.registered.remove(&id);
        }
    }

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
        assert!(parse_hotkey("ctrl+alt+w+x").is_err());
    }

    #[test]
    fn formats_display_labels() {
        assert_eq!(format_hotkey_display("ctrl+alt+w"), "Ctrl+Alt+W");
        assert_eq!(
            format_hotkey_display("win+shift+printscreen"),
            "Win+Shift+PrtSc"
        );
        assert_eq!(format_hotkey_display("f12"), "F12");
    }

    #[test]
    fn validates_swaps_skips_unchanged_disables_and_rolls_back() {
        let mut backend = FakeHotkeys::new();
        let mut active = ActiveHotkeys::default();

        // Initial apply
        apply_hotkeys(&mut backend, &mut active, "ctrl+alt+w", "ctrl+alt+v").unwrap();
        assert_eq!(backend.registered.len(), 2);
        let calls_after_init = (backend.register_calls, backend.unregister_calls);

        // Unchanged bindings -> zero OS calls
        apply_hotkeys(&mut backend, &mut active, "CTRL+ALT+W", "ctrl+alt+v").unwrap();
        assert_eq!(
            (backend.register_calls, backend.unregister_calls),
            calls_after_init
        );

        // Invalid syntax -> leaves existing bindings untouched
        assert!(apply_hotkeys(&mut backend, &mut active, "ctrl+badkey", "ctrl+alt+v").is_err());
        assert_eq!(active.effective_specs().capture, "CTRL+ALT+W");

        // Duplicate bindings -> rejected before unregistering
        assert!(apply_hotkeys(&mut backend, &mut active, "f9", "F9").is_err());
        assert_eq!(backend.registered.len(), 2);

        // Swap the two shortcuts cleanly
        apply_hotkeys(&mut backend, &mut active, "ctrl+alt+v", "ctrl+alt+w").unwrap();
        assert_eq!(
            backend.registered.get(&HOTKEY_ID_CAPTURE),
            parse_hotkey("ctrl+alt+v").unwrap().as_ref()
        );
        assert_eq!(
            backend.registered.get(&HOTKEY_ID_CLIPBOARD),
            parse_hotkey("ctrl+alt+w").unwrap().as_ref()
        );

        // Occupied shortcut -> rolls back to previous bindings
        let occupied = parse_hotkey("f10").unwrap().unwrap();
        backend.occupied_externally.insert(occupied);
        let err = apply_hotkeys(&mut backend, &mut active, "f9", "f10").unwrap_err();
        assert!(err.contains("kept previous hotkeys"));
        assert_eq!(active.effective_specs().capture, "ctrl+alt+v");
        assert_eq!(active.effective_specs().clipboard, "ctrl+alt+w");

        // Disable one shortcut with empty string
        apply_hotkeys(&mut backend, &mut active, "ctrl+alt+v", "").unwrap();
        assert_eq!(backend.registered.len(), 1);
        assert_eq!(active.effective_specs().clipboard, "");

        // Rollback failure reported accurately and state matches actual OS registrations
        let old_cap = parse_hotkey("ctrl+alt+v").unwrap().unwrap();
        backend.fail_on_restore.insert(old_cap);
        let err = apply_hotkeys(&mut backend, &mut active, "f10", "").unwrap_err();
        assert!(err.contains("rollback also failed"));
        assert!(active.capture.is_none());
        assert!(backend.registered.is_empty());
    }
}
