//! Headless Slint platform for unit tests.
//!
//! Real Slint's winit backend can only be initialised once per process, on one
//! thread. `cargo test` runs each test on its own thread, so the `#[cfg(test)]`
//! tests in `app.rs` and `main.rs` install this minimal platform instead: it
//! hands out a [`MinimalSoftwareWindow`] per window and needs no event loop.
//!
//! It is compiled only for test builds (`#[cfg(test)]` in `main.rs`) and uses
//! only the public `slint::platform` API, so it stays valid for the real crate.

use std::cell::Cell;
use std::rc::Rc;

use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, PlatformError, WindowAdapter};

/// Per-thread headless platform. Slint keeps the platform in thread-local
/// storage, so each test thread installs its own instance.
struct TestPlatform;

impl Platform for TestPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer))
    }
}

thread_local! {
    /// Whether this thread already installed [`TestPlatform`].
    static INSTALLED: Cell<bool> = const { Cell::new(false) };
}

/// Installs the headless platform on the current thread, once.
///
/// Called by every test that constructs a Slint window; a second call on the
/// same thread is a no-op (Slint would return `AlreadySet`).
pub fn install() {
    INSTALLED.with(|installed| {
        if installed.get() {
            return;
        }
        // `set_platform` fails with `AlreadySet` only if something else already
        // claimed the thread's context; in that case keep whatever is there.
        let _ = slint::platform::set_platform(Box::new(TestPlatform));
        installed.set(true);
    });
}

/// Creates a [`crate::ui::MainWindow`] on the headless platform.
///
/// # Panics
///
/// Panics if the window cannot be created — a test-only invariant.
#[must_use]
pub fn new_window() -> crate::ui::MainWindow {
    install();
    crate::ui::MainWindow::new().expect("window")
}
