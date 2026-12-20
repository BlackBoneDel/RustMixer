// rm-watchdog/build.rs
//
// The watchdog is a console-subsystem helper launched by the installer/startup
// entry; it must NOT inherit the GUI subsystem flags. The subsystem is left at
// the Rust default (console) on Windows and the build script only keeps the
// cache invalidation hook so the crate has the same shape as rm-ui.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
}
