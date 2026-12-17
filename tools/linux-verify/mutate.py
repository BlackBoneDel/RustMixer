#!/usr/bin/env python3
"""Mutation runner for the RustMixer Linux verification harness.

Each mutant applies one source edit, runs the tests of the crate that owns the
code, and reverts the file. KILLED = the suite failed; SURVIVED = the suite
still passed (a coverage gap).

Usage:
    python3 tools/linux-verify/mutate.py [--only substring] [--report path]
"""
import argparse
import json
import os
import pathlib
import subprocess
import sys

HERE = pathlib.Path(__file__).resolve().parent
REPO = HERE.parent.parent
TOOLCHAIN = pathlib.Path(os.environ.get("RM_TOOLCHAIN", "/tmp/rustenv2"))
CARGO = str(TOOLCHAIN / "rust" / "bin" / "cargo")
ENV = dict(
    os.environ,
    PATH=f"{TOOLCHAIN}/rust/bin:" + os.environ.get("PATH", ""),
    LD_LIBRARY_PATH=f"{TOOLCHAIN}/rust/lib",
    RUSTFLAGS=os.environ.get(
        "RUSTFLAGS", "-C link-self-contained=no -C link-arg=-fuse-ld=bfd"
    ),
)

# (id, path, old, new, package, kind, description)
# kind: "lib" | "ui" | "ui-ipc" | "watchdog"
MUTANTS = [
    ("m01-percent-rounding", "rm-ui/src/app.rs",
     'format!("{:.0}%", clamped * 100.0)',
     'format!("{:.0}%", clamped * 100.0 + 1.0)',
     "rm-ui", "ui", "round the master percentage up by one point"),
    ("m02-fader-clamp", "rm-ui/src/app.rs",
     'let clamped = volume.clamp(0.0, 1.0);\n        let Some(channel) = self.channels.get_mut(index) else {',
     'let clamped = volume;\n        let Some(channel) = self.channels.get_mut(index) else {',
     "rm-ui", "ui", "channel fader setter stops clamping"),
    ("m03-obs-stream-block", "rm-ui/src/app.rs",
     'if channel.loop_warning && channel.bus == BusKind::Monitor {',
     'if false {',
     "rm-ui", "ui", "allow OBS on the Stream Bus"),
    ("m04-order-sync", "rm-ui/src/app.rs",
     'profile.order = u32::try_from(index).unwrap_or(u32::MAX);',
     'profile.order = u32::try_from(index).unwrap_or(0).saturating_add(1);',
     "rm-ui", "ui", "display order written one slot too high"),
    ("m05-master-bus-name", "rm-ui/src/app.rs",
     'BusKind::Stream => "Stream"',
     'BusKind::Stream => "Monitor"',
     "rm-ui", "ui", "bus label collision"),
    ("m06-hotkey-super", "rm-ui/src/hotkeys.rs",
     '"super" | "win" | "meta" => modifiers |= Modifiers::SUPER,',
     '"super" | "win" | "meta" => modifiers |= Modifiers::ALT,',
     "rm-ui", "ui", "super/win maps to alt"),
    ("m07-hotkey-step", "rm-ui/src/hotkeys.rs",
     'pub const HOTKEY_VOLUME_STEP: f32 = 0.05;',
     'pub const HOTKEY_VOLUME_STEP: f32 = 0.5;',
     "rm-ui", "ui", "hotkey volume step is 50%"),
    ("m08-fader-clamp-mixer", "crates/rm-audio/src/mixer.rs",
     'let fader = state.fader_volume.load(Ordering::Acquire).clamp(0.0, 1.0);',
     'let fader = state.fader_volume.load(Ordering::Acquire).clamp(0.0, 2.0);',
     "rm-audio", "lib", "fader read allows 2x gain"),
    ("m09-clip-hold", "crates/rm-audio/src/mixer.rs",
     'pub const CLIP_HOLD_MS: u32 = 500;',
     'pub const CLIP_HOLD_MS: u32 = 0;',
     "rm-audio", "lib", "clip hold removed"),
    ("m10-stream-queue-depth", "crates/rm-audio/src/mixer.rs",
     'pub const STREAM_BLOCK_QUEUE_DEPTH: usize = 8;',
     'pub const STREAM_BLOCK_QUEUE_DEPTH: usize = 1;',
     "rm-audio", "lib", "block queue depth drops to 1"),
    ("m11-stream-idle-wait", "crates/rm-audio/src/stream.rs",
     'pub const STREAM_IDLE_WAIT_MS: u64 = 5;',
     'pub const STREAM_IDLE_WAIT_MS: u64 = 500;',
     "rm-audio", "lib", "stream idle wait 500 ms"),
    ("m12-loopback-gate", "crates/rm-audio/src/wasapi/capture.rs",
     'build_number >= MIN_BUILD_PROCESS_LOOPBACK',
     'build_number > MIN_BUILD_PROCESS_LOOPBACK + 1',
     "rm-audio", "lib", "process loopback gate off by one"),
    ("m13-gain-max-db", "crates/rm-dsp/src/gain.rs",
     'pub const MAX_GAIN_DB: f32 = 12.0;',
     'pub const MAX_GAIN_DB: f32 = 24.0;',
     "rm-dsp", "lib", "gain ceiling 24 dB"),
    ("m14-gate-threshold", "crates/rm-dsp/src/gate.rs",
     'pub const MIN_THRESHOLD_DB: f32 = -96.0;',
     'pub const MIN_THRESHOLD_DB: f32 = -48.0;',
     "rm-dsp", "lib", "gate threshold floor -48 dB"),
    ("m15-comp-ratio", "crates/rm-dsp/src/compressor.rs",
     'pub const MAX_RATIO: f32 = 100.0;',
     'pub const MAX_RATIO: f32 = 4.0;',
     "rm-dsp", "lib", "compressor ratio ceiling 4:1"),
    ("m16-eq-band-freq", "crates/rm-dsp/src/eq.rs",
     'pub const MIN_FREQ_HZ: f32 = 10.0;',
     'pub const MIN_FREQ_HZ: f32 = 200.0;',
     "rm-dsp", "lib", "EQ frequency floor 200 Hz"),
    ("m17-dsp-config-default", "crates/rm-dsp/src/types.rs",
     'ducking_reduction_db: -12.0,',
     'ducking_reduction_db: 12.0,',
     "rm-dsp", "lib", "ducking reduction sign flipped (spec §11.5)"),
    ("m18-profile-format", "crates/rm-config/src/profile.rs",
     'pub const CURRENT_FORMAT_VERSION: u32 = 1;',
     'pub const CURRENT_FORMAT_VERSION: u32 = 2;',
     "rm-config", "lib", "format version bumped"),
    ("m19-ipc-message-cap", "crates/rm-ipc/src/server.rs",
     'pub const MAX_MESSAGE_BYTES: usize = 64 * 1024;',
     'pub const MAX_MESSAGE_BYTES: usize = 1024;',
     "rm-ipc", "lib", "IPC message cap 1 KiB"),
    ("m20-ipc-reply-timeout", "crates/rm-ipc/src/server.rs",
     'pub const REPLY_TIMEOUT_MS: u64 = 2_000;',
     'pub const REPLY_TIMEOUT_MS: u64 = 20;',
     "rm-ipc", "lib", "IPC reply timeout 20 ms"),
    ("m21-watchdog-budget", "crates/rm-watchdog/src/main.rs",
     'const RESTORE_BUDGET_MS: u64 = 2_000;',
     'const RESTORE_BUDGET_MS: u64 = 200;',
     "rm-watchdog", "watchdog", "watchdog restore budget 200 ms"),
    ("m22-chat-default", "crates/rm-chat/src/lib.rs",
     'pub const fn is_enabled() -> bool {\n    cfg!(feature = "chat")\n}',
     'pub const fn is_enabled() -> bool {\n    true\n}',
     "rm-chat", "lib", "chat reports enabled without the feature"),
    # ---- accuracy / boundary mutants for the numeric DSP stages -----------
    ("m23-limiter-ceiling-range", "crates/rm-dsp/src/limiter.rs",
     'pub const MAX_CEILING_DB: f32 = 0.0;',
     'pub const MAX_CEILING_DB: f32 = 6.0;',
     "rm-dsp", "lib", "limiter accepts a ceiling above full scale"),
    ("m24-gain-smoothing-ms", "crates/rm-dsp/src/gain.rs",
     'pub const DEFAULT_RAMP_MS: u32 = 10;',
     'pub const DEFAULT_RAMP_MS: u32 = 0;',
     "rm-dsp", "lib", "gain changes stop being smoothed"),
    ("m25-compressor-knee-floor", "crates/rm-dsp/src/compressor.rs",
     'pub const MIN_KNEE_DB: f32 = 0.0;',
     'pub const MIN_KNEE_DB: f32 = 6.0;',
     "rm-dsp", "lib", "compressor rejects a hard knee"),
    ("m26-eq-q-range", "crates/rm-dsp/src/eq.rs",
     'pub const MIN_Q: f32 = 0.1;',
     'pub const MIN_Q: f32 = 1.0;',
     "rm-dsp", "lib", "EQ rejects wide Q values"),
    ("m27-config-format-version-parse", "crates/rm-config/src/profile.rs",
     '    if profile.format_version > CURRENT_FORMAT_VERSION {\n        return Err(ConfigError::UnsupportedVersion {\n            actual: profile.format_version,\n            max: CURRENT_FORMAT_VERSION,\n        });\n    }\n\n    Ok(profile)',
     '    if profile.format_version >= CURRENT_FORMAT_VERSION {\n        return Err(ConfigError::UnsupportedVersion {\n            actual: profile.format_version,\n            max: CURRENT_FORMAT_VERSION,\n        });\n    }\n\n    Ok(profile)',
     "rm-config", "lib", "current format version is rejected on load"),
    ("m28-backup-age-comparison", "crates/rm-config/src/backup.rs",
     'if age > max_age {',
     'if age >= max_age {',
     "rm-config", "lib", "file exactly at max age is pruned"),
    ("m29-profile-name-forbidden", "crates/rm-config/src/profile.rs",
     "if name.chars().any(|c| FORBIDDEN_NAME_CHARS.contains(&c)) {",
     "if false {",
     "rm-config", "lib", "profile names accept path separators"),
    ("m30-ipc-size-cap-uses-trimmed-line", "crates/rm-ipc/src/server.rs",
     'pub fn decode_command(line: &str) -> Result<IpcCommand, IpcError> {\n    if line.len() > MAX_MESSAGE_BYTES {',
     'pub fn decode_command(line: &str) -> Result<IpcCommand, IpcError> {\n    if line.trim().len() > MAX_MESSAGE_BYTES {',
     "rm-ipc", "lib", "message cap measured after trimming"),
    # ---- behavioural mutants (audio processing, not just constants) -------
    ("m31-limiter-overshoot", "crates/rm-dsp/src/limiter.rs",
     'let required = if peak > self.ceiling && peak > 0.0 {\n                self.ceiling / peak',
     'let required = if peak > self.ceiling && peak > 0.0 {\n                self.ceiling * 1.1 / peak',
     "rm-dsp", "lib", "limiter ceiling is 10% too high"),
    ("m32-gate-threshold-shift", "crates/rm-dsp/src/gate.rs",
     'if peak >= self.threshold {\n                self.open = true;',
     'if peak > self.threshold * 1.5 {\n                self.open = true;',
     "rm-dsp", "lib", "gate threshold shifted up by 50%"),
    ("m33-compressor-slope", "crates/rm-dsp/src/compressor.rs",
     'let slope = 1.0 - 1.0 / self.ratio;',
     'let slope = 1.0 - 1.0 / (self.ratio * 2.0);',
     "rm-dsp", "lib", "compressor slope halved"),
    ("m34-compressor-knee", "crates/rm-dsp/src/compressor.rs",
     'if self.knee_db > 0.0 && over > -half_knee && over < half_knee {',
     'if self.knee_db > 0.0 && over > half_knee && over < half_knee {',
     "rm-dsp", "lib", "soft knee region collapses to nothing"),
    ("m35-duck-hysteresis-exit", "crates/rm-dsp/src/ducking.rs",
     'exit_threshold_db: threshold_db - hysteresis_db,',
     'exit_threshold_db: threshold_db,',
     "rm-dsp", "lib", "ducking hysteresis exit equals entry"),
    ("m36-deesser-overshoot", "crates/rm-dsp/src/deesser.rs",
     'let target_db = -overshoot.min(MAX_REDUCTION_DB);',
     'let target_db = -(overshoot * 0.5).min(MAX_REDUCTION_DB);',
     "rm-dsp", "lib", "de-esser halves its reduction"),
    ("m37-gain-db-to-linear", "crates/rm-dsp/src/gain.rs",
     'Ok(10.0_f32.powf(gain_db / 20.0))',
     'Ok(10.0_f32.powf(gain_db / 10.0))',
     "rm-dsp", "lib", "dB conversion uses 10*log10 instead of 20*log10"),
    ("m38-chain-order", "crates/rm-dsp/src/chain.rs",
     'self.compressor.process_interleaved(samples);\n        self.limiter.process_interleaved(samples);',
     'self.limiter.process_interleaved(samples);\n        self.compressor.process_interleaved(samples);',
     "rm-dsp", "lib", "limiter runs before compressor"),
    ("m39-eq-low-cut-direction", "crates/rm-dsp/src/eq.rs",
     'let cos_w0 = w0.cos();',
     'let cos_w0 = -w0.cos();',
     "rm-dsp", "lib", "EQ biquad coefficients use a negated cosine"),
    ("m40-mixer-bus-routing", "crates/rm-audio/src/mixer.rs",
     'BusKind::Monitor => {\n                for (dst, src) in monitor.iter_mut().zip(block.iter()) {',
     'BusKind::Monitor => {\n                for (dst, src) in stream.iter_mut().zip(block.iter()) {',
     "rm-audio", "lib", "monitor channels are mixed into the stream bus"),
    ("m41-mixer-mute", "crates/rm-audio/src/mixer.rs",
     'let fader_target = if muted { 0.0 } else { fader };',
     'let fader_target = fader;',
     "rm-audio", "lib", "mute flag is ignored by the fader"),
    ("m42-mixer-silence-skip", "crates/rm-audio/src/mixer.rs",
     'if !Self::has_signal(block) {\n            return false;\n        }',
     'if false {\n            return false;\n        }',
     "rm-audio", "lib", "silent channels count as mixed"),
    ("m43-ring-wrap-off-by-one", "crates/rm-audio/src/mixer.rs",
     'let first_frames = to_copy.min(capacity_frames - ring_index_frames);',
     'let first_frames = to_copy.min(capacity_frames.saturating_sub(ring_index_frames + 1));',
     "rm-audio", "lib", "consumer stops one frame short of the ring wrap"),
    ("m44-mixer-scratch-guard", "crates/rm-audio/src/mixer.rs",
     '    pub fn pull_input(&mut self, frames: usize) -> bool {\n        let sample_count = frames.saturating_mul(STEREO_CHANNELS);\n        if sample_count == 0 || sample_count > self.scratch.len() {',
     '    pub fn pull_input(&mut self, frames: usize) -> bool {\n        let sample_count = frames.saturating_mul(STEREO_CHANNELS);\n        if sample_count == 0 {',
     "rm-audio", "lib", "pull_input indexes past the scratch buffer"),
    ("m45-clip-hold-not-cleared", "crates/rm-audio/src/mixer.rs",
     '} else if self.clip_hold_frames > 0 {\n            let frames_u32 = u32::try_from(frames).unwrap_or(u32::MAX);\n            self.clip_hold_frames = self.clip_hold_frames.saturating_sub(frames_u32);',
     '} else if false {\n            let frames_u32 = u32::try_from(frames).unwrap_or(u32::MAX);\n            self.clip_hold_frames = self.clip_hold_frames.saturating_sub(frames_u32);',
     "rm-audio", "lib", "clip hold never expires"),
    # ---- wave 3: engine, stream, capture, watchdog, UI state, backup ------
    ("m46-clip-threshold-value", "crates/rm-audio/src/engine.rs",
     'pub const CLIP_THRESHOLD_LINEAR: f32 = 0.988_553_1;',
     'pub const CLIP_THRESHOLD_LINEAR: f32 = 0.5;',
     "rm-audio", "lib", "clip threshold drops to -6 dBFS"),
    ("m47-meter-rms-is-peak", "crates/rm-audio/src/engine.rs",
     'let rms_l = if frames > 0 {\n        (sum_l / frames as f32).sqrt()',
     'let rms_l = if frames > 0 {\n        (sum_l / frames as f32)',
     "rm-audio", "lib", "RMS meter forgets to take the square root"),
    ("m48-meter-clamps-to-unit", "crates/rm-audio/src/engine.rs",
     'channel.vu_peak_l.store(peak_l.min(1.0), Ordering::Release);',
     'channel.vu_peak_l.store(peak_l, Ordering::Release);',
     "rm-audio", "lib", "peak meter is not clamped to 1.0"),
    ("m49-master-mute-ignored", "crates/rm-audio/src/engine.rs",
     'let target = if master_muted { 0.0 } else { master_volume };',
     'let target = master_volume;',
     "rm-audio", "lib", "master mute flag is ignored"),
    ("m50-stream-mute-ignored", "crates/rm-audio/src/engine.rs",
     'let stream_target = if stream_muted { 0.0 } else { stream_volume };',
     'let stream_target = stream_volume;',
     "rm-audio", "lib", "stream mute flag is ignored"),
    ("m51-master-volume-clamp", "crates/rm-audio/src/engine.rs",
     'let master_volume = self.master_volume.load(Ordering::Acquire).clamp(0.0, 1.0);',
     'let master_volume = self.master_volume.load(Ordering::Acquire).clamp(0.0, 2.0);',
     "rm-audio", "lib", "master volume allows 2x gain"),
    ("m52-block-clamp-removed", "crates/rm-audio/src/engine.rs",
     'for sample in block.iter_mut() {\n            *sample = sample.clamp(-1.0, 1.0);\n        }',
     'for sample in block.iter_mut() {\n            *sample = *sample;\n        }',
     "rm-audio", "lib", "monitor output is not clamped to full scale"),
    ("m53-stream-push-removed", "crates/rm-audio/src/engine.rs",
     'if let Some(producer) = &self.stream_producer {\n            let _ = producer.push_interleaved(stream_block);\n        }',
     'if let Some(_producer) = &self.stream_producer {\n        }',
     "rm-audio", "lib", "mixer stops handing blocks to the Stream Bus"),
    ("m54-engine-zeroes-output", "crates/rm-audio/src/engine.rs",
     '        block.fill(0.0);\n        if self.stream_scratch.len() < sample_count {',
     '        if self.stream_scratch.len() < sample_count {',
     "rm-audio", "lib", "render block keeps stale output when no channel mixes"),
    ("m55-engine-stream-scratch", "crates/rm-audio/src/engine.rs",
     '        let stream_block = &mut self.stream_scratch[..sample_count];\n        stream_block.fill(0.0);',
     '        let stream_block = &mut self.stream_scratch[..sample_count];',
     "rm-audio", "lib", "stream scratch keeps the previous block's tail"),
    ("m56-stream-source-empty-poll", "crates/rm-audio/src/stream.rs",
     'if popped == 0 {\n            self.empty_polls = self.empty_polls.saturating_add(1);\n        }',
     'if popped == 0 {\n        }',
     "rm-audio", "lib", "empty stream polls are not counted"),
    ("m57-stream-source-copies-frame", "crates/rm-audio/src/stream.rs",
     'out[..sample_count].copy_from_slice(block);',
     'out[..sample_count].fill(0.0);',
     "rm-audio", "lib", "stream source renders silence instead of the queued block"),
    ("m58-capture-zero-pid", "crates/rm-audio/src/capture.rs",
     'if *pid == 0 || self.workers.contains_key(session_id) {',
     'if self.workers.contains_key(session_id) {',
     "rm-audio", "lib", "capture controller tries to capture the system session"),
    ("m59-capture-error-cleared", "crates/rm-audio/src/capture.rs",
     'self.last_error = Some(error.to_string());',
     'self.last_error = None;',
     "rm-audio", "lib", "capture failure reason is not recorded"),
    ("m60-watchdog-marker-not-written", "crates/rm-audio/src/watchdog.rs",
     'let _ = std::fs::write(&path, marker_contents(pid));',
     'let _ = &path;',
     "rm-audio", "lib", "watchdog marker is never written for the current run"),
    ("m61-watchdog-marker-not-removed", "crates/rm-audio/src/watchdog.rs",
     'let _ = std::fs::remove_file(path);',
     'let _ = path;',
     "rm-audio", "lib", "clean shutdown leaves the marker behind"),
    ("m62-watchdog-recovered-flag", "crates/rm-audio/src/watchdog.rs",
     'let recovered = path.exists();',
     'let recovered = false;',
     "rm-audio", "lib", "an existing marker is not reported as a crash"),
    ("m63-ui-save-on-close-skip", "rm-ui/src/app.rs",
     'if self.profile.backup.auto_backup_on_close {',
     'if false {',
     "rm-ui", "ui", "backup snapshot is skipped on close"),
    ("m64-ui-default-language", "rm-ui/src/config_bridge.rs",
     'pub const DEFAULT_LANGUAGE: &str = "en";',
     'pub const DEFAULT_LANGUAGE: &str = "es";',
     "rm-ui", "ui", "unsupported language falls back to Spanish"),
    ("m65-config-max-files", "crates/rm-config/src/backup.rs",
     'let excess = kept.len().saturating_sub(max_files);',
     'let excess = kept.len().saturating_sub(max_files).saturating_sub(1);',
     "rm-config", "lib", "one excess backup file is left behind"),
    ("m66-config-atomic-filename", "crates/rm-config/src/profile.rs",
     'format!("{name}.toml")',
     'format!("{name}.toml.tmp")',
     "rm-config", "lib", "profiles are saved under the temp suffix"),
    ("m67-config-list-ext", "crates/rm-config/src/profile.rs",
     'if path.extension().and_then(std::ffi::OsStr::to_str) != Some("toml") {',
     'if false {',
     "rm-config", "lib", "profile listing stops filtering by extension"),
    # ---- wave 4: UI state, hotkeys, IPC decoding, config validation -------
    ("m68-ui-push-master-volume", "rm-ui/src/app.rs",
     '                if let Some(shared) = &self.shared_master_monitor_vol {\n                    shared.store(clamped, Ordering::Release);\n                }',
     '                if let Some(_shared) = &self.shared_master_monitor_vol {\n                }',
     "rm-ui", "ui", "UI master volume never reaches the engine atomic"),
    ("m69-ui-toggle-master-mute", "rm-ui/src/app.rs",
     'self.master_stream_muted = !self.master_stream_muted;',
     'self.master_stream_muted = false;',
     "rm-ui", "ui", "Stream master mute cannot be toggled on"),
    ("m70-ui-switch-profile-active", "rm-ui/src/app.rs",
     '        self.profile = loaded;\n        Ok(())',
     '        Ok(())',
     "rm-ui", "ui", "switching profile does not make it the active profile"),
    ("m71-ui-channel-mute-mirror", "rm-ui/src/app.rs",
     'crate::audio_bridge::mirror_mute(&state, muted);',
     'let _ = (&state, muted);',
     "rm-ui", "ui", "channel mute is not mirrored into the live engine state"),
    ("m72-ui-percent-clamp", "rm-ui/src/app.rs",
     'pub fn percent_text(volume: f32) -> String {\n    let clamped = volume.clamp(0.0, 1.0);',
     'pub fn percent_text(volume: f32) -> String {\n    let clamped = volume;',
     "rm-ui", "ui", "percent text stops clamping out-of-range values"),
    ("m73-ui-save-profile-as-name", "rm-ui/src/app.rs",
     '        renamed.name = name.to_owned();\n        let path = save_profile(&self.paths, &renamed)?;',
     '        let path = save_profile(&self.paths, &renamed)?;',
     "rm-ui", "ui", "save-as keeps the old profile name inside the file"),
    ("m74-hotkey-empty-modifiers", "rm-ui/src/hotkeys.rs",
     '    let modifiers = if modifiers == Modifiers::empty() {\n        None\n    } else {\n        Some(modifiers)\n    };',
     '    let modifiers = Some(modifiers);',
     "rm-ui", "ui", "bare keys keep an empty modifier set"),
    ("m75-hotkey-control-alias", "rm-ui/src/hotkeys.rs",
     '"ctrl" | "control" => modifiers |= Modifiers::CONTROL,',
     '"ctrl" => modifiers |= Modifiers::CONTROL,',
     "rm-ui", "ui", "\"control\" is no longer accepted as a modifier"),
    ("m76-hotkey-digit-map", "rm-ui/src/hotkeys.rs",
     '"7" => Code::Digit7,',
     '"7" => Code::Digit8,',
     "rm-ui", "ui", "digit 7 maps to 8"),
    ("m77-ui-profile-format-version", "crates/rm-config/src/profile.rs",
     '    let profile: AppProfile = toml::from_str(contents).map_err(|source| ConfigError::ParseError {',
     '    let profile: AppProfile = toml::from_str(contents).map_err(|_source| ConfigError::ProfileNotFound { path: "x".to_owned() }) //',
     "rm-config", "lib", "parse errors are reported as missing profiles (syntax check)"),
    ("m78-ipc-encode-newline", "crates/rm-ipc/src/server.rs",
     '    let mut text = serde_json::to_string(command)?;\n    text.push(\'\\n\');',
     '    let mut text = serde_json::to_string(command)?;', 
     "rm-ipc", "lib", "encoded commands lose their frame terminator"),
    ("m79-ipc-decode-response-cap", "crates/rm-ipc/src/server.rs",
     'pub fn decode_response(line: &str) -> Result<IpcResponse, IpcError> {\n    if line.len() > MAX_MESSAGE_BYTES {',
     'pub fn decode_response(line: &str) -> Result<IpcResponse, IpcError> {\n    if line.len() > MAX_MESSAGE_BYTES * 2 {',
     "rm-ipc", "lib", "responses get twice the size cap"),
    ("m80-ipc-empty-guid-validation", "crates/rm-ipc/src/server.rs",
     '            if session_guid.is_empty() {\n                return Err(IpcResponse::Error {\n                    message: "session_guid must not be empty".to_owned(),\n                });\n            }\n            if clamp_volume(*volume).is_none() {',
     '            if clamp_volume(*volume).is_none() {',
     "rm-ipc", "lib", "SetVolume accepts an empty session guid"),
    ("m81-chat-flag-const", "crates/rm-chat/src/lib.rs",
     'pub const fn is_enabled() -> bool {\n    cfg!(feature = "chat")\n}',
     'pub const fn is_enabled() -> bool {\n    !cfg!(feature = "chat")\n}',
     "rm-chat", "lib", "chat feature flag is inverted"),
    ("m82-config-default-language-field", "crates/rm-config/src/types.rs",
     'ui_language: String::from("en"),',
     'ui_language: String::from("es"),',
     "rm-config", "lib", "default profile language becomes Spanish"),
    ("m83-config-default-fader", "crates/rm-audio/src/types.rs",
     '            fader_volume: 1.0,\n            muted: false,\n            bus: BusKind::Monitor,\n            order: 0,\n            visible: true,\n            dsp: DspConfig::default(),',
     '            fader_volume: 0.5,\n            muted: false,\n            bus: BusKind::Monitor,\n            order: 0,\n            visible: true,\n            dsp: DspConfig::default(),',
     "rm-audio", "lib", "new channel profiles start at half volume"),
    ("m84-ui-channel-bus-toggle-persist", "rm-ui/src/app.rs",
     '                profile.bus = bus;',
     '                profile.bus = BusKind::Monitor;',
     "rm-ui", "ui", "bus toggle is not persisted to the profile entry"),
]



def run_tests(pkg, kind, timeout=900):
    args = [CARGO, "test", "--offline", "-q", "-p", pkg]
    if kind == "ui":
        args += ["--bin", "rustmixer"]
    elif kind == "ui-ipc":
        args += ["--bin", "rustmixer", "--features", "ipc-api"]
    elif kind == "watchdog":
        args += ["--bin", "rm-watchdog"]
    else:
        args += ["--lib"]
    r = subprocess.run(args, cwd=HERE, env=ENV, capture_output=True, text=True, timeout=timeout)
    return r.returncode == 0, r.stdout + r.stderr


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--report", default=str(HERE / "mutants-report.json"))
    ap.add_argument("--only", default="")
    args = ap.parse_args()
    results = []
    for mid, rel, old, new, pkg, kind, desc in MUTANTS:
        if args.only and args.only not in mid:
            continue
        path = REPO / rel
        src = path.read_text()
        count = src.count(old)
        if count != 1:
            print(f"MISS {mid}: pattern count {count} in {rel}", flush=True)
            results.append(dict(id=mid, status="pattern-missing", count=count))
            continue
        path.write_text(src.replace(old, new, 1))
        try:
            ok, _ = run_tests(pkg, kind)
        except subprocess.TimeoutExpired:
            ok = False
        finally:
            path.write_text(src)
        status = "SURVIVED" if ok else "KILLED"
        print(f"{status:9} {mid:34} {desc}", flush=True)
        results.append(dict(id=mid, status=status, desc=desc, file=rel, package=pkg, kind=kind))
    pathlib.Path(args.report).write_text(json.dumps(results, indent=1))
    killed = sum(1 for r in results if r["status"] == "KILLED")
    total = sum(1 for r in results if r["status"] in ("KILLED", "SURVIVED"))
    print(f"\n{killed}/{total} mutants killed")
    return 0 if killed == total and total == len(results) else 1


if __name__ == "__main__":
    sys.exit(main())
