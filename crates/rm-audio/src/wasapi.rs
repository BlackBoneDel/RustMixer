//! WASAPI integration layer — the only place in the workspace where `unsafe`
//! is authorised (§6.3).
//!
//! Submodules are declared here with the file-per-module layout required by
//! §6.5 (no `mod.rs`).

pub mod capture;
pub mod com;
pub mod render;

pub mod output;
