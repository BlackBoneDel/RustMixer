//! Minimal offline stand-in for `once_cell` (re-exports `std::sync::OnceLock`).
pub mod sync {
    pub use std::sync::{LazyLock, OnceLock};
}
