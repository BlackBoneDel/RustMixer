//! Coordination with `rm-watchdog` (§0.9).
//!
//! Placeholder for the first commit. On a crash the watchdog restores every
//! session volume to `1.0` in under 2 seconds; on the next start the engine
//! reports [`crate::types::SessionEvent::CrashRecovered`] to the UI.
//!
//! // TODO (rm-audio): implement watchdog coordination (crash recovery) in Step 7.
