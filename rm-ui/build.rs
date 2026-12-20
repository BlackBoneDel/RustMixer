// rm-ui/build.rs
//
// This build script does four things, in order:
//   1. Compiles the .slint files under rm-ui/ui/
//   2. Embeds the Windows manifest (DPI, UAC, compatibility GUIDs)
//   3. Embeds the application icon
//   4. Embeds the VERSIONINFO metadata for the .exe
//
// Build dependencies (rm-ui/Cargo.toml [build-dependencies]):
//   slint-build    = { workspace = true }
//   embed-resource = { workspace = true }

fn main() {
    // 1. COMPILE SLINT FILES
    // Generates Rust code from rm-ui/ui/main.slint.
    // Fails the build on any syntax error in the .slint sources.
    slint_build::compile("ui/main.slint").expect("Slint compilation failed — check ui/main.slint");

    // 2 + 3 + 4. WINDOWS RESOURCES (manifest + icon + VERSIONINFO)
    // embed_resource::compile() invokes rc.exe (MSVC) or windres (MinGW) to
    // compile the .rc file into a .res that the linker embeds in the .exe.
    // On non-Windows platforms this call is a no-op.
    embed_resource::compile("assets/rustmixer.rc", embed_resource::NONE);

    // 5. LINKER INSTRUCTIONS (reinforcement — also present in .cargo/config.toml)
    // Guarded by target OS: the MSVC link.exe rejects /SUBSYSTEM when the
    // workspace is checked from a non-Windows host (CI lint job).
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rustc-link-arg=/SUBSYSTEM:WINDOWS");
        println!("cargo:rustc-link-arg=/ENTRY:mainCRTStartup");
    }

    // 6. CACHE INVALIDATION
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=ui/main.slint");
    println!("cargo:rerun-if-changed=ui/components");
    println!("cargo:rerun-if-changed=ui/themes");
    println!("cargo:rerun-if-changed=assets/rustmixer.ico");
    println!("cargo:rerun-if-changed=assets/rustmixer.manifest");
    println!("cargo:rerun-if-changed=assets/rustmixer.rc");
}
