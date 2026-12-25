//! Exclusive mode (Product 3, feature `exclusive-mode`).
//!
//! When one application takes the output endpoint in exclusive mode, the
//! Monitor Bus must stop mixing every other session and the Stream Bus must
//! stay silent, otherwise RustMixer would either fight for the endpoint or
//! feed stale audio back into the stream. The canonical package names the
//! feature (`exclusive-mode`) but leaves the mechanism open, so this module
//! keeps the state in one small, lock-light handle:
//!
//! * [`ExclusiveMode`] is shared between the UI/IPC threads and the render
//!   thread (through [`crate::engine::AudioEngine::exclusive_mode`]). The
//!   audio thread never takes the mutex: it reads the `active` flag and the
//!   owner [`SessionId`] from atomics with `Acquire` (§3.1).
//! * [`ExclusiveMode::owner`] returns the UI-facing [`ExclusiveOwner`] (the
//!   session plus its display label) for status lines and the window banner.
//! * [`ExclusiveMode::enter`] / [`ExclusiveMode::leave`] / [`toggle`] are the
//!   only transitions; every user of the handle goes through them so the
//!   atomics and the mutex-guarded label can never disagree.
//!
//! The mixer implements the suspension: while an owner is active, only that
//! session's channel is processed and mixed, the remaining channels are
//! drained and muted (their meters go to zero), the soundboard is paused and
//! the Stream Bus renders silence. Leaving exclusive mode resumes the normal
//! mix on the next block.

use crate::types::SessionId;
use parking_lot::Mutex;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// Current holder of the exclusive output, as shown to the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExclusiveOwner {
    /// Session that is sounding exclusively.
    pub session_id: SessionId,
    /// Display label (process name or the channel's custom name).
    pub label: String,
}

/// Shared exclusive-mode handle (UI/IPC threads write, render thread reads).
#[derive(Debug, Default)]
pub struct ExclusiveMode {
    /// `1` while an owner is active, `0` otherwise. `Release`/`Acquire`.
    active: AtomicU32,
    /// Raw `SessionId.0` of the owner (meaningful only while `active` is 1).
    owner_id: AtomicU64,
    /// UI-facing owner description (label), guarded by a short mutex that the
    /// audio thread never touches.
    owner: Mutex<Option<ExclusiveOwner>>,
}

impl ExclusiveMode {
    /// Creates an inactive handle.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Gives exclusive output to `session_id` under `label`.
    ///
    /// Returns `true` when the owner or its label changed, `false` when the
    /// same session was already the owner with the same label.
    pub fn enter(&self, session_id: SessionId, label: &str) -> bool {
        let mut owner = self.owner.lock();
        let changed = !matches!(
            owner.as_ref(),
            Some(current) if current.session_id == session_id && current.label == label
        );
        *owner = Some(ExclusiveOwner {
            session_id,
            label: label.to_owned(),
        });
        // Publish the id before the flag so the render thread never observes
        // `active = 1` with a stale owner id.
        self.owner_id.store(session_id.0, Ordering::Release);
        self.active.store(1, Ordering::Release);
        changed
    }

    /// Leaves exclusive mode.
    ///
    /// Returns `true` when an owner was active before the call.
    pub fn leave(&self) -> bool {
        let mut owner = self.owner.lock();
        let was_active = owner.take().is_some();
        // Clear the flag before the id so the render thread never pairs
        // `active = 1` with a zeroed id.
        self.active.store(0, Ordering::Release);
        self.owner_id.store(0, Ordering::Release);
        was_active
    }

    /// Flips exclusive mode for `session_id`: leaves when it already owns the
    /// output, enters otherwise.
    ///
    /// Returns `true` when the handle's state changed.
    pub fn toggle(&self, session_id: SessionId, label: &str) -> bool {
        if self.owns(session_id) {
            self.leave()
        } else {
            let _ = self.enter(session_id, label);
            true
        }
    }

    /// Returns `true` while an exclusive owner is active.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire) != 0
    }

    /// Returns `true` when `session_id` is the active exclusive owner.
    #[must_use]
    pub fn owns(&self, session_id: SessionId) -> bool {
        self.owner_id_of() == Some(session_id)
    }

    /// Hot-path read: the active owner id, or `None` when inactive.
    ///
    /// Reads the flag first and the id second (both `Acquire`); the writers
    /// publish them in the opposite order, so the pair is always coherent.
    #[must_use]
    pub fn owner_id_of(&self) -> Option<SessionId> {
        if self.active.load(Ordering::Acquire) == 0 {
            return None;
        }
        Some(SessionId(self.owner_id.load(Ordering::Acquire)))
    }

    /// Returns the UI-facing owner description (`None` while inactive).
    #[must_use]
    pub fn owner(&self) -> Option<ExclusiveOwner> {
        self.owner.lock().clone()
    }

    /// Returns the display label of the active owner (empty when inactive).
    #[must_use]
    pub fn owner_label(&self) -> String {
        self.owner().map(|owner| owner.label).unwrap_or_default()
    }
}

#[cfg(test)]
// Test code relaxes the production lint policy for readability (§6.2 allows
// local `#[allow]` with a justification); tests use `expect` / `unwrap`
// (§4.1 permits them under `#[cfg(test)]`).
#[allow(
    clippy::expect_used,
    clippy::missing_docs_in_private_items,
    clippy::unwrap_used
)]
mod tests {
    use super::ExclusiveMode;
    use crate::types::SessionId;

    fn id(name: &str) -> SessionId {
        SessionId::from_guid_str(name)
    }

    #[test]
    fn the_handle_starts_inactive() {
        let mode = ExclusiveMode::new();
        assert!(!mode.is_active());
        assert_eq!(mode.owner(), None);
        assert_eq!(mode.owner_id_of(), None);
        assert_eq!(mode.owner_label(), "");
        assert!(!mode.owns(id("spotify")));
        assert!(
            !mode.leave(),
            "leaving an inactive handle reports no change"
        );
    }

    #[test]
    fn entering_publishes_owner_id_and_label_for_the_hot_path() {
        let mode = ExclusiveMode::new();
        let spotify = id("spotify");
        assert!(mode.enter(spotify, "Spotify"));
        assert!(mode.is_active());
        assert!(mode.owns(spotify));
        assert!(!mode.owns(id("discord")));
        assert_eq!(mode.owner_id_of(), Some(spotify));
        assert_eq!(mode.owner_label(), "Spotify");
        let owner = mode.owner().expect("owner");
        assert_eq!(owner.session_id, spotify);
        assert_eq!(owner.label, "Spotify");

        // Re-entering the same owner with the same label is not a change; a
        // new label is.
        assert!(!mode.enter(spotify, "Spotify"));
        assert!(mode.enter(spotify, "Spotify Premium"));
        assert_eq!(mode.owner_label(), "Spotify Premium");
    }

    #[test]
    fn leaving_clears_the_hot_path_and_reports_whether_it_was_active() {
        let mode = ExclusiveMode::new();
        let spotify = id("spotify");
        assert!(mode.toggle(spotify, "Spotify"));
        assert!(mode.is_active());
        assert!(mode.toggle(spotify, "Spotify"), "second toggle leaves");
        assert!(!mode.is_active());
        assert_eq!(mode.owner(), None);
        assert_eq!(mode.owner_id_of(), None);
        // Toggling an inactive handle enters and reports the change.
        assert!(mode.toggle(spotify, "Spotify"));
        assert!(mode.is_active());
        assert!(mode.leave());
    }

    #[test]
    fn a_second_session_takes_the_output_from_the_first() {
        let mode = ExclusiveMode::new();
        let spotify = id("spotify");
        let game = id("game");
        assert!(mode.enter(spotify, "Spotify"));
        assert!(mode.enter(game, "Game"));
        assert!(mode.owns(game));
        assert!(!mode.owns(spotify));
        assert_eq!(mode.owner_label(), "Game");
        assert!(mode.leave());
        assert!(!mode.is_active());
        assert!(!mode.leave());
    }
}
