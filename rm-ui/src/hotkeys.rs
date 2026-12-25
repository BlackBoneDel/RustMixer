//! Global hotkeys (Step 9 of §10) through `global-hotkey` 0.6.
//!
//! The hotkey map lives in the active `AppProfile` ([`rm_config::types::HotkeyMap`]).
//! Hotkey strings use a compact `"Ctrl+Shift+M"` syntax parsed here into
//! [`HotKey`] values; an unparseable binding is logged and skipped so a typo in
//! a profile file can never prevent the application from starting.
//!
//! Threading: on Windows `global-hotkey` requires a Win32 message loop on the
//! same thread that created the manager. Slint's event loop runs on the UI
//! thread, and the manager is created there as well; the hotkey events are
//! polled by the UI refresh timer through [`HotkeyManager::poll`] (no extra
//! thread, no extra event loop). The manager is created once at startup and
//! its registrations stay active for the process lifetime; editing the hotkey
//! map in the Settings UI calls [`HotkeyManager::replace`] from the UI thread.

use global_hotkey::hotkey::{Code, HotKey, Modifiers};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use rm_config::types::HotkeyMap;
use std::collections::HashMap;

/// A user action bound to a global hotkey.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HotkeyAction {
    /// Toggle mute on the Monitor Bus.
    ToggleMonitorMute,
    /// Toggle mute on the Stream Bus.
    ToggleStreamMute,
    /// Raise Monitor Bus volume by one step.
    VolumeUpMonitor,
    /// Lower Monitor Bus volume by one step.
    VolumeDownMonitor,
    /// Toggle Mini mode (handled by the UI).
    ToggleMiniMode,
}

/// Volume step applied by [`HotkeyAction::VolumeUpMonitor`] /
/// [`HotkeyAction::VolumeDownMonitor`]: 5 % of full scale.
pub const HOTKEY_VOLUME_STEP: f32 = 0.05;

/// Parses a `"Ctrl+Shift+M"` style binding into a [`HotKey`].
///
/// Modifiers are case-insensitive (`ctrl`/`control`, `shift`, `alt`,
/// `super`/`win`); the final token is a key name: a single letter `A`–`Z`, a
/// digit `0`–`9`, `F1`–`F24`, or one of `Space`, `Tab`, `Up`, `Down`, `Left`,
/// `Right`, `Home`, `End`, `Insert`, `Delete`, `PageUp`, `PageDown`.
///
/// Returns `None` for anything else (including an empty string).
#[must_use]
pub fn parse_hotkey(binding: &str) -> Option<HotKey> {
    let trimmed = binding.trim();
    if trimmed.is_empty() {
        return None;
    }

    let mut modifiers = Modifiers::empty();
    let mut key_token: Option<&str> = None;

    for token in trimmed.split('+') {
        let part = token.trim();
        if part.is_empty() {
            return None;
        }
        if key_token.is_some() {
            // A modifier appearing after the key is invalid.
            return None;
        }
        match part.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => modifiers |= Modifiers::CONTROL,
            "shift" => modifiers |= Modifiers::SHIFT,
            "alt" => modifiers |= Modifiers::ALT,
            "super" | "win" | "meta" => modifiers |= Modifiers::SUPER,
            _ => key_token = Some(part),
        }
    }

    let key = code_from_token(key_token?)?;
    // No modifier tokens at all -> `modifiers` stays empty; `HotKey::new` wants
    // `None` rather than an empty set so the binding matches only the bare key.
    let modifiers = if modifiers == Modifiers::empty() {
        None
    } else {
        Some(modifiers)
    };
    Some(HotKey::new(modifiers, key))
}

/// Maps the key token of a binding to a [`Code`].
fn code_from_token(token: &str) -> Option<Code> {
    let upper = token.to_ascii_uppercase();
    let code = match upper.as_str() {
        "A" => Code::KeyA,
        "B" => Code::KeyB,
        "C" => Code::KeyC,
        "D" => Code::KeyD,
        "E" => Code::KeyE,
        "F" => Code::KeyF,
        "G" => Code::KeyG,
        "H" => Code::KeyH,
        "I" => Code::KeyI,
        "J" => Code::KeyJ,
        "K" => Code::KeyK,
        "L" => Code::KeyL,
        "M" => Code::KeyM,
        "N" => Code::KeyN,
        "O" => Code::KeyO,
        "P" => Code::KeyP,
        "Q" => Code::KeyQ,
        "R" => Code::KeyR,
        "S" => Code::KeyS,
        "T" => Code::KeyT,
        "U" => Code::KeyU,
        "V" => Code::KeyV,
        "W" => Code::KeyW,
        "X" => Code::KeyX,
        "Y" => Code::KeyY,
        "Z" => Code::KeyZ,
        "0" => Code::Digit0,
        "1" => Code::Digit1,
        "2" => Code::Digit2,
        "3" => Code::Digit3,
        "4" => Code::Digit4,
        "5" => Code::Digit5,
        "6" => Code::Digit6,
        "7" => Code::Digit7,
        "8" => Code::Digit8,
        "9" => Code::Digit9,
        "SPACE" => Code::Space,
        "TAB" => Code::Tab,
        "UP" => Code::ArrowUp,
        "DOWN" => Code::ArrowDown,
        "LEFT" => Code::ArrowLeft,
        "RIGHT" => Code::ArrowRight,
        "HOME" => Code::Home,
        "END" => Code::End,
        "INSERT" => Code::Insert,
        "DELETE" => Code::Delete,
        "PAGEUP" => Code::PageUp,
        "PAGEDOWN" => Code::PageDown,
        "F1" => Code::F1,
        "F2" => Code::F2,
        "F3" => Code::F3,
        "F4" => Code::F4,
        "F5" => Code::F5,
        "F6" => Code::F6,
        "F7" => Code::F7,
        "F8" => Code::F8,
        "F9" => Code::F9,
        "F10" => Code::F10,
        "F11" => Code::F11,
        "F12" => Code::F12,
        "F13" => Code::F13,
        "F14" => Code::F14,
        "F15" => Code::F15,
        "F16" => Code::F16,
        "F17" => Code::F17,
        "F18" => Code::F18,
        "F19" => Code::F19,
        "F20" => Code::F20,
        "F21" => Code::F21,
        "F22" => Code::F22,
        "F23" => Code::F23,
        "F24" => Code::F24,
        _ => return None,
    };
    Some(code)
}

/// Resolves the configured bindings of a [`HotkeyMap`] into
/// `(HotKey, HotkeyAction)` pairs, skipping invalid entries.
#[must_use]
pub fn resolve_bindings(map: &HotkeyMap) -> Vec<(HotKey, HotkeyAction)> {
    let configured = [
        (map.mute_monitor.as_deref(), HotkeyAction::ToggleMonitorMute),
        (map.mute_stream.as_deref(), HotkeyAction::ToggleStreamMute),
        (
            map.volume_up_monitor.as_deref(),
            HotkeyAction::VolumeUpMonitor,
        ),
        (
            map.volume_down_monitor.as_deref(),
            HotkeyAction::VolumeDownMonitor,
        ),
        (
            map.toggle_mini_mode.as_deref(),
            HotkeyAction::ToggleMiniMode,
        ),
    ];

    let mut resolved: Vec<(HotKey, HotkeyAction)> = Vec::new();
    for (binding, action) in configured {
        let Some(text) = binding else { continue };
        match parse_hotkey(text) {
            Some(hotkey) => resolved.push((hotkey, action)),
            None => tracing::warn!(binding = text, ?action, "ignoring invalid hotkey binding"),
        }
    }
    resolved
}

/// Owns the `global-hotkey` manager and the action lookup table.
///
/// Creation can fail (for example when the manager cannot register a Win32
/// hotkey); in that case the application logs a warning and continues without
/// hotkeys, as hotkeys are optional (§9.2 degradable features).
pub struct HotkeyManager {
    /// The underlying `global-hotkey` manager; kept alive for the process
    /// lifetime so the registrations stay active.
    _manager: GlobalHotKeyManager,
    /// Maps a hotkey id to the action it triggers.
    actions: HashMap<u32, HotkeyAction>,
}

// §6.2 exception: several of these methods are called by the unit
// tests and by the Slint handlers only, which `cargo clippy` does not
// analyse (no `--all-targets`).
#[allow(dead_code)]
impl HotkeyManager {
    /// Creates the manager and registers every valid binding in `map`.
    ///
    /// # Errors
    ///
    /// Returns the `global-hotkey` error when the manager cannot be created.
    /// Individual registration failures are logged and skipped.
    pub fn new(map: &HotkeyMap) -> Result<Self, global_hotkey::Error> {
        let manager = GlobalHotKeyManager::new()?;
        let mut actions = HashMap::new();
        for (hotkey, action) in resolve_bindings(map) {
            match manager.register(hotkey) {
                Ok(()) => {
                    actions.insert(hotkey.id(), action);
                },
                Err(error) => {
                    tracing::warn!(%error, ?action, "failed to register global hotkey");
                },
            }
        }
        Ok(Self {
            _manager: manager,
            actions,
        })
    }

    /// Non-blocking poll for hotkey presses; returns the action, if any.
    ///
    /// Only `Pressed` events trigger actions (`Released` events are ignored so
    /// a toggle is not applied twice per key press).
    #[must_use]
    pub fn poll(&self) -> Option<HotkeyAction> {
        let receiver = GlobalHotKeyEvent::receiver();
        loop {
            match receiver.try_recv() {
                Ok(event) if event.state() == HotKeyState::Pressed => {
                    if let Some(action) = self.actions.get(&event.id()) {
                        return Some(*action);
                    }
                },
                Ok(_) => {},
                Err(_) => return None,
            }
        }
    }

    /// Re-registers all bindings from `map`, replacing the previous set.
    ///
    /// Must be called on the UI thread (same thread that created the manager).
    /// Bindings that fail to register are logged and skipped.
    pub fn replace(&mut self, map: &HotkeyMap) {
        let mut actions = HashMap::new();
        for (hotkey, action) in resolve_bindings(map) {
            match self._manager.register(hotkey) {
                Ok(()) => {
                    actions.insert(hotkey.id(), action);
                },
                Err(error) => {
                    tracing::warn!(%error, ?action, "failed to register global hotkey");
                },
            }
        }
        self.actions = actions;
    }

    /// Returns the number of registered bindings.
    #[must_use]
    pub fn len(&self) -> usize {
        self.actions.len()
    }

    /// Returns `true` when no binding was registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.actions.is_empty()
    }
}

#[cfg(test)]
// Test code relaxes the production lint policy for readability (§6.2 allows
// local `#[allow]` with a justification); tests use `expect` / `unwrap`
// (§4.1 permits them under `#[cfg(test)]`).
#[allow(
    clippy::arithmetic_side_effects,
    clippy::expect_used,
    clippy::missing_docs_in_private_items,
    clippy::unwrap_used
)]
mod tests {
    use super::{parse_hotkey, resolve_bindings, HOTKEY_VOLUME_STEP};
    use global_hotkey::hotkey::{Code, Modifiers};
    use rm_config::types::HotkeyMap;

    #[test]
    fn parses_modifiers_and_letters() {
        // `HotKey::new` assigns a fresh numeric id each call, so equality is
        // checked on the semantic fields (modifiers + key code).
        // `HotKey` in `global-hotkey` 0.6 exposes `mods: Modifiers` (never an
        // `Option`; empty when the binding has no modifier token) and `key`.
        let assert_binding = |binding: &str, mods: Modifiers, key: Code| {
            let parsed = parse_hotkey(binding).expect("valid binding");
            assert_eq!(parsed.mods, mods, "modifiers of {binding}");
            assert_eq!(parsed.key, key, "key code of {binding}");
        };
        assert_binding(
            "Ctrl+Shift+M",
            Modifiers::CONTROL | Modifiers::SHIFT,
            Code::KeyM,
        );
        assert_binding("alt+f4", Modifiers::ALT, Code::F4);
        assert_binding("A", Modifiers::empty(), Code::KeyA);
        // "control" is accepted as an alias for "ctrl".
        assert_binding("Control+K", Modifiers::CONTROL, Code::KeyK);
        assert_binding(
            "CONTROL+SHIFT+K",
            Modifiers::CONTROL | Modifiers::SHIFT,
            Code::KeyK,
        );
    }

    #[test]
    fn every_digit_maps_to_its_own_key() {
        let digits = [
            ("0", Code::Digit0),
            ("1", Code::Digit1),
            ("2", Code::Digit2),
            ("3", Code::Digit3),
            ("4", Code::Digit4),
            ("5", Code::Digit5),
            ("6", Code::Digit6),
            ("7", Code::Digit7),
            ("8", Code::Digit8),
            ("9", Code::Digit9),
        ];
        for (token, code) in digits {
            let parsed = parse_hotkey(token).expect("digit binding");
            assert_eq!(parsed.key, code, "digit {token}");
            assert_eq!(
                parsed.mods,
                Modifiers::empty(),
                "digit {token} must not carry modifiers"
            );
        }
    }

    #[test]
    fn maps_super_win_and_meta_to_the_super_modifier() {
        for binding in ["super+k", "win+k", "meta+k", "SUPER+K"] {
            let parsed = parse_hotkey(binding).expect("valid binding");
            assert_eq!(parsed.mods, Modifiers::SUPER, "{binding}");
            assert_eq!(parsed.key, Code::KeyK, "{binding}");
        }
        // Every modifier combination round-trips without collapsing.
        let parsed = parse_hotkey("Ctrl+Alt+Shift+Super+F12").expect("valid binding");
        assert_eq!(
            parsed.mods,
            Modifiers::CONTROL | Modifiers::ALT | Modifiers::SHIFT | Modifiers::SUPER
        );
        assert_eq!(parsed.key, Code::F12);
    }

    #[test]
    fn maps_navigation_and_editing_key_tokens() {
        for (token, code) in [
            ("Space", Code::Space),
            ("Tab", Code::Tab),
            ("Up", Code::ArrowUp),
            ("Down", Code::ArrowDown),
            ("Left", Code::ArrowLeft),
            ("Right", Code::ArrowRight),
            ("Home", Code::Home),
            ("End", Code::End),
            ("Insert", Code::Insert),
            ("Delete", Code::Delete),
            ("PageUp", Code::PageUp),
            ("PageDown", Code::PageDown),
            ("0", Code::Digit0),
            ("9", Code::Digit9),
            ("F24", Code::F24),
        ] {
            let parsed = parse_hotkey(token).expect(token);
            assert_eq!(parsed.key, code, "{token}");
            assert_eq!(parsed.mods, Modifiers::empty(), "{token}");
        }
    }

    #[test]
    fn rejects_malformed_bindings() {
        assert_eq!(parse_hotkey(""), None);
        assert_eq!(parse_hotkey("Ctrl+"), None);
        assert_eq!(parse_hotkey("Ctrl+Shift"), None);
        assert_eq!(parse_hotkey("Ctrl+Bogus"), None);
    }

    #[test]
    fn resolves_only_valid_bindings() {
        let map = HotkeyMap {
            mute_monitor: Some("Ctrl+Shift+M".to_owned()),
            mute_stream: Some("not a hotkey".to_owned()),
            toggle_mini_mode: None,
            volume_up_monitor: Some("Ctrl+Up".to_owned()),
            volume_down_monitor: None,
        };
        let resolved = resolve_bindings(&map);
        assert_eq!(resolved.len(), 2);
    }

    #[test]
    fn volume_step_is_five_percent() {
        assert!((HOTKEY_VOLUME_STEP - 0.05).abs() < f32::EPSILON);
    }
}
