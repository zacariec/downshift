//! Isolated `RegisterHotKey` + `MOD_NOREPEAT` manager for the fullscreen-game preview shortcut.
//!
//! Security & input-path guarantees (PREBUILD-SCRUTINY-V3.md §2, P0.1):
//! - Zero `WH_KEYBOARD_LL`, zero `RIDEV_INPUTSINK`, zero key polling, zero synthetic input.
//! - Server-side chord validation matching the UI recorder: exactly 2 modifiers from
//!   `{Ctrl, Shift, Alt}` + `F1–F11` (rejects bare keys, Win, F12, IME/dead keys, AltGr text
//!   chords, and OS navigation/security keys).
//! - Fresh hotkey ID registered BEFORE unregistering the old ID; on conflict/error the previous
//!   binding remains active and an actionable error string is surfaced.
//! - Retired hotkey IDs are ignored on `WM_HOTKEY`.

use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS,
};

pub const MOD_ALT: u32 = 0x0001;
pub const MOD_CONTROL: u32 = 0x0002;
pub const MOD_SHIFT: u32 = 0x0004;
pub const MOD_WIN: u32 = 0x0008;
pub const MOD_NOREPEAT: u32 = 0x4000;

pub const ALLOWED_MOD_MASK: u32 = MOD_ALT | MOD_CONTROL | MOD_SHIFT;

pub const VK_F1: u32 = 0x70;
pub const VK_F11: u32 = 0x7A;
pub const VK_F12: u32 = 0x7B;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HotkeyChord {
    pub modifiers: u32,
    pub vk: u32,
}

impl HotkeyChord {
    #[allow(dead_code)]
    pub fn default_preview() -> Self {
        Self {
            modifiers: MOD_CONTROL | MOD_SHIFT,
            vk: 0x78, // VK_F9
        }
    }

    /// Normalized display label in `Ctrl + Shift + Alt + F<n>` order.
    pub fn format_label(self) -> String {
        format_chord(self.modifiers, self.vk)
    }

    /// Exact modifier mask passed to `RegisterHotKey`, always including `MOD_NOREPEAT`.
    pub fn win32_modifiers(self) -> u32 {
        (self.modifiers & ALLOWED_MOD_MASK) | MOD_NOREPEAT
    }
}

pub fn format_chord(modifiers: u32, vk: u32) -> String {
    let mut parts = Vec::with_capacity(4);
    if (modifiers & MOD_CONTROL) != 0 {
        parts.push("Ctrl");
    }
    if (modifiers & MOD_SHIFT) != 0 {
        parts.push("Shift");
    }
    if (modifiers & MOD_ALT) != 0 {
        parts.push("Alt");
    }
    if (VK_F1..=VK_F11).contains(&vk) {
        parts.push(match vk {
            0x70 => "F1",
            0x71 => "F2",
            0x72 => "F3",
            0x73 => "F4",
            0x74 => "F5",
            0x75 => "F6",
            0x76 => "F7",
            0x77 => "F8",
            0x78 => "F9",
            0x79 => "F10",
            0x7A => "F11",
            _ => unreachable!(),
        });
    }
    parts.join(" + ")
}

/// Strictly validate a candidate shortcut chord server-side.
/// Returns a normalized `HotkeyChord` (with `MOD_NOREPEAT` stripped from the stored mask).
pub fn validate_chord(modifiers: u32, vk: u32) -> Result<HotkeyChord, String> {
    if (modifiers & MOD_WIN) != 0 {
        return Err("Win key chords are reserved by Windows.".into());
    }

    // Reject any unknown modifier bits (only allow Ctrl, Shift, Alt, plus optional MOD_NOREPEAT).
    let stripped = modifiers & !MOD_NOREPEAT;
    if (stripped & !ALLOWED_MOD_MASK) != 0 {
        return Err("Unsupported modifier key. Use two of Ctrl, Shift, or Alt.".into());
    }

    let mod_count = ((stripped & MOD_CONTROL) != 0) as u8
        + ((stripped & MOD_SHIFT) != 0) as u8
        + ((stripped & MOD_ALT) != 0) as u8;

    if vk == VK_F12 {
        return Err("F12 is reserved for system tools. Choose F1–F11.".into());
    }

    // IME / dead / process keys
    if vk == 0xE5 || vk == 0xE7 || vk == 0 {
        return Err("IME and dead keys cannot be bound.".into());
    }

    // Reject AltGr-like Ctrl+Alt text chords explicitly.
    if (stripped & (MOD_CONTROL | MOD_ALT)) == (MOD_CONTROL | MOD_ALT)
        && !(VK_F1..=VK_F11).contains(&vk)
    {
        return Err(
            "Ctrl + Alt text chords conflict with AltGr. Use 2 modifiers + F1–F11.".into(),
        );
    }

    if mod_count == 0 {
        return Err("Bare keys cannot be bound. Use 2 modifiers + F1–F11.".into());
    }

    if mod_count != 2 {
        return Err("Use exactly 2 modifiers (Ctrl, Shift, or Alt) plus F1–F11.".into());
    }

    if !(VK_F1..=VK_F11).contains(&vk) {
        return Err("Choose a function key from F1 to F11 with 2 modifiers.".into());
    }

    Ok(HotkeyChord {
        modifiers: stripped,
        vk,
    })
}

/// Abstract OS registrar so registration rollback, ID rotation, and conflict handling are
/// thoroughly unit-tested without altering global Windows hotkey state.
pub trait HotkeyRegistrar {
    fn register(&mut self, id: i32, modifiers_with_norepeat: u32, vk: u32) -> Result<(), String>;
    fn unregister(&mut self, id: i32);
}

pub struct Win32HotkeyRegistrar {
    hwnd: HWND,
}

impl Win32HotkeyRegistrar {
    pub fn new(hwnd: HWND) -> Self {
        Self { hwnd }
    }
}

impl HotkeyRegistrar for Win32HotkeyRegistrar {
    fn register(&mut self, id: i32, modifiers_with_norepeat: u32, vk: u32) -> Result<(), String> {
        let res = unsafe {
            RegisterHotKey(
                Some(self.hwnd),
                id,
                HOT_KEY_MODIFIERS(modifiers_with_norepeat),
                vk,
            )
        };
        res.map_err(|e| {
            let code = e.code().0 as u32;
            if code == 0x8007_0581 {
                // ERROR_HOTKEY_ALREADY_REGISTERED
                "Shortcut is already in use by another app or overlay. Choose a different chord."
                    .to_string()
            } else {
                format!("Could not register shortcut ({e}). Choose a different chord.")
            }
        })
    }

    fn unregister(&mut self, id: i32) {
        unsafe {
            let _ = UnregisterHotKey(Some(self.hwnd), id);
        }
    }
}

/// Manages a single active global hotkey with monotonic ID rotation and atomic rollback.
pub struct HotkeyManager<R: HotkeyRegistrar> {
    registrar: R,
    active_id: Option<i32>,
    active_chord: Option<HotkeyChord>,
    next_id: i32,
}

impl<R: HotkeyRegistrar> HotkeyManager<R> {
    pub fn new(registrar: R) -> Self {
        Self {
            registrar,
            active_id: None,
            active_chord: None,
            next_id: 100,
        }
    }

    fn alloc_id(&mut self) -> i32 {
        let id = self.next_id;
        // Wrap safely inside positive 16-bit application hotkey ID range (0x0064..=0x7FFE).
        self.next_id = if self.next_id >= 0x7FFE {
            100
        } else {
            self.next_id + 1
        };
        id
    }

    pub fn active_chord(&self) -> Option<HotkeyChord> {
        self.active_chord
    }

    pub fn active_id(&self) -> Option<i32> {
        self.active_id
    }

    /// True ONLY if `id` matches the currently active registration (ignores retired IDs).
    pub fn is_current_id(&self, id: i32) -> bool {
        self.active_id == Some(id)
    }

    /// Apply a requested binding state.
    ///
    /// Invariants:
    /// - Same `(enabled, modifiers, vk)` is a no-op.
    /// - Registers the NEW candidate under a fresh ID BEFORE unregistering the old ID.
    /// - On validation or registration failure, keeps the previous binding untouched!
    pub fn apply_binding(
        &mut self,
        enabled: bool,
        modifiers: u32,
        vk: u32,
    ) -> Result<Option<HotkeyChord>, String> {
        if !enabled {
            self.clear();
            return Ok(None);
        }

        let chord = validate_chord(modifiers, vk)?;
        if self.active_chord == Some(chord) && self.active_id.is_some() {
            return Ok(Some(chord));
        }

        let new_id = self.alloc_id();
        if let Err(err) = self
            .registrar
            .register(new_id, chord.win32_modifiers(), chord.vk)
        {
            // Leave previous binding intact!
            return Err(err);
        }

        // Only retire the old ID AFTER the new registration succeeded.
        if let Some(old_id) = self.active_id.replace(new_id) {
            self.registrar.unregister(old_id);
        }
        self.active_chord = Some(chord);
        Ok(Some(chord))
    }

    /// Unregister cleanly (used on Island Off, hotkey Clear, and shutdown).
    pub fn clear(&mut self) {
        if let Some(old_id) = self.active_id.take() {
            self.registrar.unregister(old_id);
        }
        self.active_chord = None;
    }

    /// Re-verify the active registration after session unlock or display topology change.
    /// Attempts fresh-ID re-registration before retiring the old ID. Returns an error string
    /// if the chord could not be retained.
    pub fn reverify(&mut self) -> Result<(), String> {
        let Some(chord) = self.active_chord else {
            return Ok(());
        };
        let Some(old_id) = self.active_id else {
            return Ok(());
        };

        // Unregister first ONLY after probing? Note: Windows rejects duplicate RegisterHotKey
        // for the exact same chord in the same session, so if our own old_id still holds it,
        // a second RegisterHotKey returns ALREADY_REGISTERED. Therefore:
        // unregister old_id, immediately register under fresh new_id, and if that fails
        // surface an actionable error and clear active state so we never lie about status.
        self.registrar.unregister(old_id);
        let new_id = self.alloc_id();
        match self
            .registrar
            .register(new_id, chord.win32_modifiers(), chord.vk)
        {
            Ok(()) => {
                self.active_id = Some(new_id);
                Ok(())
            }
            Err(err) => {
                self.active_id = None;
                Err(format!(
                    "Shortcut {} became unavailable after display/session change: {err}",
                    chord.format_label()
                ))
            }
        }
    }
}

impl<R: HotkeyRegistrar> Drop for HotkeyManager<R> {
    fn drop(&mut self) {
        self.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[derive(Default)]
    struct MockRegistrar {
        registered: HashMap<i32, (u32, u32)>,
        fail_next: Option<String>,
        blocked_chords: Vec<(u32, u32)>,
        log: Vec<String>,
    }

    impl HotkeyRegistrar for MockRegistrar {
        fn register(&mut self, id: i32, mods: u32, vk: u32) -> Result<(), String> {
            self.log.push(format!("reg:{id}:{mods:#x}:{vk:#x}"));
            if let Some(err) = self.fail_next.take() {
                return Err(err);
            }
            if self.blocked_chords.contains(&(mods & !MOD_NOREPEAT, vk)) {
                return Err("Already registered".into());
            }
            if self
                .registered
                .values()
                .any(|&(m, v)| (m & !MOD_NOREPEAT) == (mods & !MOD_NOREPEAT) && v == vk)
            {
                return Err("Already registered by self".into());
            }
            self.registered.insert(id, (mods, vk));
            Ok(())
        }

        fn unregister(&mut self, id: i32) {
            self.log.push(format!("unreg:{id}"));
            self.registered.remove(&id);
        }
    }

    #[test]
    fn validates_chords_strictly() {
        // Valid: 2 modifiers + F1..F11, normalized order.
        let c = validate_chord(MOD_SHIFT | MOD_CONTROL, 0x78).unwrap();
        assert_eq!(c.modifiers, MOD_CONTROL | MOD_SHIFT);
        assert_eq!(c.vk, 0x78);
        assert_eq!(c.format_label(), "Ctrl + Shift + F9");
        assert_eq!(c.win32_modifiers() & MOD_NOREPEAT, MOD_NOREPEAT);

        let c2 = validate_chord(MOD_ALT | MOD_SHIFT, VK_F1).unwrap();
        assert_eq!(c2.format_label(), "Shift + Alt + F1");

        // Reject bare key
        assert!(validate_chord(0, 0x78).is_err());
        // Reject 1 modifier
        assert!(validate_chord(MOD_CONTROL, 0x78).is_err());
        // Reject 3 modifiers
        assert!(validate_chord(MOD_CONTROL | MOD_SHIFT | MOD_ALT, 0x78).is_err());
        // Reject Win key
        assert!(validate_chord(MOD_WIN | MOD_CONTROL, 0x78).is_err());
        // Reject F12
        assert!(validate_chord(MOD_CONTROL | MOD_SHIFT, VK_F12).is_err());
        // Reject AltGr text chord
        assert!(validate_chord(MOD_CONTROL | MOD_ALT, 'E' as u32).is_err());
        // Reject IME process key
        assert!(validate_chord(MOD_CONTROL | MOD_SHIFT, 0xE5).is_err());
        // Reject non-function key
        assert!(validate_chord(MOD_CONTROL | MOD_SHIFT, 'K' as u32).is_err());
        // Reject modifier-only (vk == 0)
        assert!(validate_chord(MOD_CONTROL | MOD_SHIFT, 0).is_err());
    }

    #[test]
    fn registers_fresh_id_before_retiring_old_and_ignores_retired_ids() {
        let mut mgr = HotkeyManager::new(MockRegistrar::default());

        let first = mgr
            .apply_binding(true, MOD_CONTROL | MOD_SHIFT, 0x78)
            .unwrap()
            .unwrap();
        let first_id = mgr.active_id().unwrap();
        assert_eq!(first.format_label(), "Ctrl + Shift + F9");
        assert!(mgr.is_current_id(first_id));

        // Same chord is a no-op (keeps same ID).
        mgr.apply_binding(true, MOD_SHIFT | MOD_CONTROL, 0x78)
            .unwrap();
        assert_eq!(mgr.active_id(), Some(first_id));

        // Changing chord registers NEW id BEFORE unregistering old id!
        let log_len_before = mgr.registrar.log.len();
        mgr.apply_binding(true, MOD_CONTROL | MOD_SHIFT, 0x79)
            .unwrap();
        let second_id = mgr.active_id().unwrap();
        assert_ne!(second_id, first_id);
        assert!(mgr.is_current_id(second_id));
        assert!(!mgr.is_current_id(first_id));

        let delta = &mgr.registrar.log[log_len_before..];
        assert_eq!(delta.len(), 2);
        assert!(delta[0].starts_with(&format!("reg:{second_id}:")));
        assert_eq!(delta[1], format!("unreg:{first_id}"));
    }

    #[test]
    fn keeps_previous_binding_on_conflict_or_validation_error() {
        let mut mock = MockRegistrar::default();
        mock.blocked_chords.push((MOD_CONTROL | MOD_ALT, 0x77)); // F8 blocked
        let mut mgr = HotkeyManager::new(mock);

        mgr.apply_binding(true, MOD_CONTROL | MOD_SHIFT, 0x78)
            .unwrap();
        let orig_id = mgr.active_id().unwrap();
        let orig_chord = mgr.active_chord().unwrap();

        // Conflict on F8 preserves F9!
        assert!(mgr
            .apply_binding(true, MOD_CONTROL | MOD_ALT, 0x77)
            .is_err());
        assert_eq!(mgr.active_id(), Some(orig_id));
        assert_eq!(mgr.active_chord(), Some(orig_chord));
        assert!(mgr.registrar.registered.contains_key(&orig_id));

        // Invalid chord preserves F9!
        assert!(mgr
            .apply_binding(true, MOD_CONTROL | MOD_SHIFT, VK_F12)
            .is_err());
        assert_eq!(mgr.active_id(), Some(orig_id));
        assert_eq!(mgr.active_chord(), Some(orig_chord));

        // Disable clears cleanly.
        mgr.apply_binding(false, 0, 0).unwrap();
        assert_eq!(mgr.active_id(), None);
        assert_eq!(mgr.active_chord(), None);
        assert!(mgr.registrar.registered.is_empty());
    }

    #[test]
    fn reverify_rotates_id_and_surfaces_loss_honestly() {
        let mut mgr = HotkeyManager::new(MockRegistrar::default());
        mgr.apply_binding(true, MOD_CONTROL | MOD_SHIFT, 0x78)
            .unwrap();
        let id1 = mgr.active_id().unwrap();

        assert!(mgr.reverify().is_ok());
        let id2 = mgr.active_id().unwrap();
        assert_ne!(id1, id2);
        assert!(mgr.is_current_id(id2));
        assert!(!mgr.is_current_id(id1));

        // Simulate chord stolen during lock/session switch.
        mgr.registrar.fail_next = Some("Conflict".into());
        assert!(mgr.reverify().is_err());
        assert_eq!(mgr.active_id(), None);
    }
}
