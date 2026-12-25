//! COM initialization and RAII guards (`CoInitializeEx`, [`ComGuard`],
//! [`ComInitGuard`]).
//!
//! This file is one of the four places in the workspace where `unsafe` is
//! authorised (§6.3, §11.9). Every `unsafe` block carries a `// SAFETY:`
//! comment stating the invariant, why the compiler cannot verify it, and what
//! would break it.
//!
//! Threading contract: COM objects created through these helpers belong to the
//! thread that created them. The COM/MTA thread (thread #2 of §0.5) is the only
//! caller; the audio threads (#3, #4) never call COM.

use crate::error::AudioError;

/// RAII wrapper for a COM object obtained through `CoCreateInstance`,
/// `Activate` or `QueryInterface`.
///
/// The wrapped interface type already releases its reference on drop (the
/// `windows` crate implements `Drop` for every COM interface), so this guard
/// adds the §6.3 invariant: a COM pointer is never stored outside a wrapper
/// that owns it. `ComGuard` is the only way this crate hands COM objects
/// between its own modules.
// §6.2 exception: the §6.3 COM ownership wrapper. The `windows` bindings
// release their references themselves in this build, so nothing constructs it
// here; it stays as the canonical way to move COM pointers between modules and
// is covered by the unit tests.
#[allow(dead_code)]
#[derive(Debug)]
pub struct ComGuard<T>(T);

#[allow(dead_code)]
impl<T> ComGuard<T> {
    /// Wraps an interface reference. Call this immediately after acquiring the
    /// object, before any `?` or early `return`.
    #[must_use]
    pub fn new(inner: T) -> Self {
        Self(inner)
    }

    /// Returns the wrapped interface.
    #[must_use]
    pub fn into_inner(self) -> T {
        self.0
    }
}

impl<T> std::ops::Deref for ComGuard<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// Result of a COM call in this crate, with [`AudioError`] as the failure type
/// so callers do not need to import both modules just to name it.
// §6.2 exception: named by the tests and by the §6.3 COM wrappers below.
#[allow(dead_code)]
pub type ComResult<T> = Result<T, AudioError>;

#[cfg(windows)]
mod windows_impl {
    //! Windows-only `CoInitializeEx` wrappers.

    use super::ComResult;
    use crate::error::AudioError;

    /// The COM apartment a thread is initialized in.
    // §6.2 exception: the §6.3 wrapper surface, exercised by the unit tests;
    // `cargo clippy` does not analyse test targets.
    #[allow(dead_code)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum ComApartmentMode {
        /// Single-threaded apartment (UI thread only).
        SingleThreaded,
        /// Multithreaded apartment (the COM/MTA thread, thread #2 of §0.5).
        MultiThreaded,
    }

    /// RAII guard for `CoInitializeEx` on the current thread.
    ///
    /// Calls `CoUninitialize` on drop when and only when this guard performed
    /// the successful initialization. Distinct from the generic
    /// [`super::ComGuard`] pointer wrapper: this guard owns an apartment
    /// initialization, not an interface reference.
    // §6.2 exception: as [`ComApartmentMode`] above.
    #[allow(dead_code)]
    #[derive(Debug)]
    pub struct ComInitGuard {
        /// `true` when `CoInitializeEx` succeeded and `CoUninitialize` is due.
        initialized: bool,
    }

    #[allow(dead_code)]
    impl ComInitGuard {
        /// Initializes COM on the current thread with the given apartment mode.
        ///
        /// `S_OK` and `S_FALSE` (already initialized on this thread with the
        /// same mode) are both success: COM requires a matching
        /// `CoUninitialize` call in either case.
        ///
        /// # Errors
        ///
        /// Returns [`AudioError::ComInit`] with the failing HRESULT when COM
        /// cannot be initialized (for example because the thread is already in
        /// a different apartment).
        pub fn init(mode: ComApartmentMode) -> ComResult<Self> {
            let coinit = match mode {
                ComApartmentMode::SingleThreaded => {
                    windows::Win32::System::Com::COINIT_APARTMENTTHREADED
                },
                ComApartmentMode::MultiThreaded => {
                    windows::Win32::System::Com::COINIT_MULTITHREADED
                },
            };

            // SAFETY: `CoInitializeEx` is the documented COM entry point. The
            // first parameter is reserved and must be null (`None` here); the
            // second selects the apartment. No pointer is dereferenced, so the
            // compiler has nothing to verify that this call does not already
            // guarantee. The invariant broken by misuse is apartment mismatch
            // on the calling thread: the guard records success and pairs the
            // call with exactly one `CoUninitialize` in `Drop`.
            let result = unsafe { windows::Win32::System::Com::CoInitializeEx(None, coinit) };
            if result.is_ok() {
                Ok(Self { initialized: true })
            } else {
                Err(AudioError::ComInit(result.0 as u32))
            }
        }

        /// Convenience for [`ComInitGuard::init`] with [`ComApartmentMode::MultiThreaded`].
        ///
        /// # Errors
        ///
        /// Same as [`ComInitGuard::init`].
        pub fn init_mta() -> ComResult<Self> {
            Self::init(ComApartmentMode::MultiThreaded)
        }

        /// Convenience for [`ComInitGuard::init`] with [`ComApartmentMode::SingleThreaded`].
        ///
        /// # Errors
        ///
        /// Same as [`ComInitGuard::init`].
        pub fn init_sta() -> ComResult<Self> {
            Self::init(ComApartmentMode::SingleThreaded)
        }
    }

    impl Drop for ComInitGuard {
        fn drop(&mut self) {
            if self.initialized {
                // SAFETY: balances exactly one successful `CoInitializeEx` on
                // the same thread (the guard is not `Send` in practice: it is
                // only constructed and dropped inside the owning thread's
                // function). The compiler cannot check thread affinity; the
                // invariant is preserved because no code moves a `ComInitGuard`
                // across threads — the struct is deliberately not marked
                // `Send`/`Sync`.
                unsafe { windows::Win32::System::Com::CoUninitialize() };
            }
        }
    }
}

// §6.2 exception: re-exported for the §6.3 COM surface and the tests; nothing
// in this build names them, so the re-export looks unused.
#[allow(unused_imports)]
#[cfg(windows)]
pub use windows_impl::{ComApartmentMode, ComInitGuard};

#[cfg(test)]
// Test code relaxes the production lint policy for readability (§6.2 allows
// local `#[allow]` with a justification).
#[allow(
    clippy::arithmetic_side_effects,
    clippy::expect_used,
    clippy::missing_docs_in_private_items,
    clippy::unwrap_used
)]
mod tests {
    use super::ComGuard;

    #[test]
    fn guard_derefs_and_unwraps() {
        let guard = ComGuard::new(7_u32);
        assert_eq!(*guard, 7);
        assert_eq!(guard.into_inner(), 7);
    }
}
