//! Minimal offline stand-in for `global-hotkey` 0.6 (API surface used by `hotkeys.rs`).
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver};

#[derive(Debug)]
pub struct Error;

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("global-hotkey stub error")
    }
}
impl std::error::Error for Error {}

pub mod hotkey {
    use super::AtomicU32;
    use std::sync::atomic::Ordering;

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct Modifiers(pub u32);
    impl Modifiers {
        #[must_use]
        pub const fn empty() -> Self {
            Self(0)
        }
        pub const CONTROL: Self = Self(1);
        pub const SHIFT: Self = Self(2);
        pub const ALT: Self = Self(4);
        pub const SUPER: Self = Self(8);
    }
    impl std::ops::BitOr for Modifiers {
        type Output = Self;
        fn bitor(self, rhs: Self) -> Self {
            Self(self.0 | rhs.0)
        }
    }
    impl std::ops::BitOrAssign for Modifiers {
        fn bitor_assign(&mut self, rhs: Self) {
            self.0 |= rhs.0;
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    #[allow(non_camel_case_types)]
    pub enum Code {
        KeyA, KeyB, KeyC, KeyD, KeyE, KeyF, KeyG, KeyH, KeyI, KeyJ, KeyK, KeyL, KeyM,
        KeyN, KeyO, KeyP, KeyQ, KeyR, KeyS, KeyT, KeyU, KeyV, KeyW, KeyX, KeyY, KeyZ,
        F1, F2, F3, F4, F5, F6, F7, F8, F9, F10, F11, F12,
        Digit0, Digit1, Digit2, Digit3, Digit4, Digit5, Digit6, Digit7, Digit8, Digit9,
        Space, Escape, Enter, Tab, Backspace, CapsLock, ShiftLeft, ShiftRight,
        ControlLeft, ControlRight, AltLeft, AltRight, SuperLeft, SuperRight,
        ArrowUp, ArrowDown, ArrowLeft, ArrowRight, Home, End, Insert, Delete,
        PageUp, PageDown, Minus, Equal, BracketLeft, BracketRight, Backslash,
        Semicolon, Quote, Backquote, Comma, Period, Slash, Numpad0, Numpad1,
        Numpad2, Numpad3, Numpad4, Numpad5, Numpad6, Numpad7, Numpad8, Numpad9,
        PrintScreen, ScrollLock, Pause, ContextMenu,
        F13, F14, F15, F16, F17, F18, F19, F20, F21, F22, F23, F24,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct HotKey {
        pub id: u32,
        pub mods: Option<Modifiers>,
        pub key: Code,
    }

    static NEXT: AtomicU32 = AtomicU32::new(1);

    impl HotKey {
        #[must_use]
        pub fn new(mods: Option<Modifiers>, key: Code) -> Self {
            let id = NEXT.fetch_add(1, Ordering::SeqCst);
            Self { id, mods, key }
        }
        #[must_use]
        pub fn id(&self) -> u32 {
            self.id
        }
        #[must_use]
        pub fn mods(&self) -> Option<Modifiers> {
            self.mods
        }
        #[must_use]
        pub fn key(&self) -> Code {
            self.key
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotKeyState {
    Pressed,
    Released,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HotKeyEvent {
    id: u32,
    state: HotKeyState,
}

impl HotKeyEvent {
    #[must_use]
    pub fn id(&self) -> u32 {
        self.id
    }
    #[must_use]
    pub fn state(&self) -> HotKeyState {
        self.state
    }
}

pub struct GlobalHotKeyEvent;
impl GlobalHotKeyEvent {
    #[must_use]
    pub fn receiver() -> Receiver<HotKeyEvent> {
        mpsc::channel().1
    }
}

#[derive(Debug, Default)]
pub struct GlobalHotKeyManager {
    registered: HashMap<u32, ()>,
}
impl GlobalHotKeyManager {
    /// # Errors
    /// Never fails in the stub.
    pub fn new() -> Result<Self, Error> {
        Ok(Self::default())
    }
    /// # Errors
    /// Never fails in the stub.
    pub fn register(&self, hotkey: hotkey::HotKey) -> Result<(), Error> {
        let _ = hotkey;
        Ok(())
    }
    /// # Errors
    /// Never fails in the stub.
    pub fn unregister(&self, hotkey: hotkey::HotKey) -> Result<(), Error> {
        let _ = hotkey;
        Ok(())
    }
}
