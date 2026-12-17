//! RustMixer crash watchdog (§0.9, §10 Step 7).
//!
//! Placeholder for the first commit. On a crash of `rustmixer.exe` the
//! watchdog restores every audio session volume to `1.0` in under 2 seconds.
//! It speaks the `RustMixerControl` pipe protocol through `rm-ipc` and uses
//! the Win32 COM API directly for `ISimpleAudioVolume`; it never imports
//! `rm-audio`.
//!
//! // TODO (rm-watchdog): implement the pipe client and volume restoration in Step 7 of §10.

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_ansi(false)
        .init();

    tracing::info!(
        pipe = rm_ipc::PIPE_PATH,
        "rm-watchdog placeholder started; implementation arrives in Step 7"
    );
    Ok(())
}
