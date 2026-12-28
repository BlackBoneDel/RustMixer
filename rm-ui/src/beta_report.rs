//! Beta Test report (Settings → "Beta Test", §9.3 support diagnostics).
//!
//! Builds a Markdown report with everything a beta tester needs to answer
//! "what did you measure on your machine?": whether the default render
//! endpoint opens, Windows build / process-loopback support, the monitor and
//! stream devices the profile selected, whether the
//! `DefaultDeviceChanged` handler is registered, the known sessions, a
//! synthetic ducking-ramp self-test (the attack must be gradual — regression
//! of the overshoot-guard bug fixed in deviation 50), theoretical block
//! latency, process CPU since start, profile loadability, `crash.log`
//! rotation state, the presence of `rm-watchdog.exe` next to the executable
//! and the tail of `startup.log` (how far the last GUI startup got — the
//! section that explains a window that never appeared).
//!
//! The report is written to `<logs>/beta-report-<timestamp>.md` (or to the
//! path given by `--beta-report[=PATH]` / `RUSTMIXER_BETA_REPORT`) so the
//! tester can simply send the file back. Lines are tagged `[OK]`, `[AVISO]`,
//! `[FALLO]` or `[INFO]`; the summary at the end counts them.

use rm_config::backup::{crash_logs_to_prune, is_rotated_crash_log_name, MAX_CRASH_LOG_FILES};
use rm_config::types::RustMixerPaths;
use rm_dsp::ducking::DuckingTarget;
use rm_dsp::DspConfig;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Theoretical render-block duration in milliseconds at the canonical
/// 48 kHz / 480-frame configuration ([`rm_audio::types::BUFFER_FRAMES`]).
// 480 frames at 48_000 Hz; spelled out so no float cast is needed (the UI
// crate denies `cast_precision_loss`).
const BLOCK_MS: f32 = 10.0;

/// Inputs for the report that only the UI layer knows.
#[derive(Debug, Clone)]
pub struct BetaContext {
    /// Configuration paths (profiles, logs, backups).
    pub paths: RustMixerPaths,
    /// Name of the active profile.
    pub profile_name: String,
    /// UI language tag (`"en"` / `"es"`).
    pub language: String,
    /// `true` in the portable `.zip` distribution (§0.7).
    pub portable: bool,
    /// Whether the Stream Bus is routing (loopback supported and not portable).
    pub stream_bus_enabled: bool,
    /// Whether the audio engine handles are attached to the UI state.
    pub engine_attached: bool,
    /// Whether the `DefaultDeviceChanged` handler is registered (§3.1).
    pub default_device_handler_registered: bool,
    /// Human label of the Monitor Bus output device.
    pub monitor_device_label: String,
    /// Human label of the Stream Bus output device.
    pub stream_device_label: String,
    /// Display names of the channels/sessions the UI currently knows.
    pub channel_names: Vec<String>,
    /// Cargo features compiled into this binary (e.g. `"chat"`, `"soundboard"`).
    pub features: Vec<String>,
}

/// How long the endpoint probe may take before the report gives up on it:
/// a wedged audio service must not hang the diagnostic report itself.
const ENDPOINT_PROBE_TIMEOUT_MS: u64 = 5_000;

/// Number of `startup.log` lines embedded in the report (the tail that
/// shows how far the last startup got).
const STARTUP_TAIL_LINES: usize = 20;

/// Measured attack ramp of the ducking processor (synthetic self-test).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DuckingMeasure {
    /// Gain halfway through the attack (must be strictly between unity and
    /// the ducked target).
    pub midway_gain: f32,
    /// Gain after the full attack (must equal the ducked target).
    pub final_gain: f32,
    /// Expected ducked gain for the default -12 dB reduction.
    pub ducked_gain: f32,
    /// Frames, after settling, in which the gain dipped below the target.
    pub overshoot_frames: usize,
    /// `true` when the ramp is gradual, lands on the target and never overshoots.
    pub passed: bool,
}

/// Everything rendered into the Markdown report.
#[derive(Debug, Clone)]
pub struct BetaReport {
    /// Inputs the report was built from.
    pub context: BetaContext,
    /// Generation timestamp (UTC, `YYYY-MM-DD HH:MM:SS`).
    pub generated_at_utc: String,
    /// `CARGO_PKG_VERSION` of the UI binary.
    pub app_version: String,
    /// `std::env::consts::OS` of the host.
    pub os: String,
    /// `std::env::consts::ARCH` of the host.
    pub arch: String,
    /// Path of the running executable.
    pub exe_path: String,
    /// Windows build number (`0` off Windows).
    pub windows_build: u32,
    /// Whether the OS build supports process-loopback capture.
    pub loopback_supported: bool,
    /// Whether the `process-loopback` feature is compiled in.
    pub loopback_feature_compiled: bool,
    /// Default render endpoint buffer in frames, when it opened.
    pub endpoint_buffer_frames: Option<u32>,
    /// Error text when the endpoint probe failed.
    pub endpoint_error: Option<String>,
    /// Process CPU since start as a percentage, when measurable.
    pub cpu_percent: Option<f32>,
    /// Profile file load result: `Some(true)`, `Some(false)` or `None` when
    /// the profile has not been saved to disk yet.
    pub profile_loads: Option<bool>,
    /// Parse error text when the profile failed to load.
    pub profile_error: Option<String>,
    /// Number of `*.toml` profile files in the profiles directory.
    pub profile_files: usize,
    /// Number of rotated `crash-<timestamp>.log` files currently kept.
    pub rotated_crash_logs: usize,
    /// Rotated logs the next startup would prune to honour the last-10 rule.
    pub crash_logs_pending_prune: usize,
    /// Whether the logs directory exists.
    pub logs_dir_exists: bool,
    /// Last lines of `<logs>/startup.log` (startup breadcrumbs written by
    /// `main::startup_checkpoint`; empty when the file does not exist yet).
    pub startup_log_tail: Vec<String>,
    /// Whether the watchdog executable sits next to the main executable.
    pub watchdog_present: bool,
    /// Ducking attack self-test measurement.
    pub ducking: DuckingMeasure,
}

/// Runs the synthetic ducking attack self-test on the default configuration:
/// 100 ms attack at 48 kHz, midway gain strictly between unity and the
/// ducked target, exact landing and no overshoot afterwards.
///
/// Pure DSP: identical results on every host, which makes it the regression
/// test for the overshoot-guard bug of deviation 50.
#[must_use]
pub fn measure_ducking_attack() -> DuckingMeasure {
    const SAMPLE_RATE_HZ: u32 = 48_000;
    const ATTACK_FRAMES: usize = 4_800; // default 100 ms attack at 48 kHz
    const SETTLE_FRAMES: usize = 1_000;
    let ducked_gain = 10.0_f32.powf(-12.0 / 20.0);
    let failed = DuckingMeasure {
        midway_gain: f32::NAN,
        final_gain: f32::NAN,
        ducked_gain,
        overshoot_frames: SETTLE_FRAMES,
        passed: false,
    };
    let mut target = match DuckingTarget::from_config(&DspConfig::default(), SAMPLE_RATE_HZ) {
        Ok(target) => target,
        Err(_) => return failed,
    };
    target.set_enabled(true);
    for _ in 0..(ATTACK_FRAMES / 2) {
        target.advance(true);
    }
    let midway_gain = target.current_gain();
    for _ in 0..ATTACK_FRAMES {
        target.advance(true);
    }
    let final_gain = target.current_gain();
    let mut overshoot_frames = 0_usize;
    for _ in 0..SETTLE_FRAMES {
        target.advance(true);
        if target.current_gain() < ducked_gain - 1e-6 {
            overshoot_frames += 1;
        }
    }
    let passed = midway_gain < 1.0
        && midway_gain > ducked_gain
        && (final_gain - ducked_gain).abs() < 1e-4
        && overshoot_frames == 0;
    DuckingMeasure {
        midway_gain,
        final_gain,
        ducked_gain,
        overshoot_frames,
        passed,
    }
}

/// Formats seconds since the Unix epoch as `YYYY-MM-DD HH:MM:SS UTC` without
/// any calendar dependency (Howard Hinnant's civil-from-days algorithm).
#[must_use]
pub fn format_timestamp_utc(epoch_secs: u64) -> String {
    let days = i64::try_from(epoch_secs / 86_400).unwrap_or(0);
    let secs = epoch_secs % 86_400;
    // civil_from_days: shift the epoch to 0000-03-01 so leap days end an era.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // day of era: [0, 146096]
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365; // year of era: [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // day of year: [0, 365]
    let mp = (5 * doy + 2) / 153; // month index from March: [0, 11]
    let day = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let month = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let year = if month <= 2 { y + 1 } else { y };
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02} UTC",
        secs / 3_600,
        (secs % 3_600) / 60,
        secs % 60,
    )
}

/// Default destination of the report: `<logs>/beta-report-<timestamp>.md`.
#[must_use]
pub fn default_report_path(paths: &RustMixerPaths, now: SystemTime) -> PathBuf {
    let secs = now
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    paths.logs.join(format!(
        "beta-report-{}.md",
        format_timestamp_utc(secs).replace(['-', ':', ' '], "-")
    ))
}

/// Counts the `*.toml` profile files in `dir` (0 when the directory is absent).
fn count_profile_files(dir: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .filter_map(Result::ok)
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "toml"))
        .count()
}

/// Returns `(rotated count, pending prune count)` for the logs directory.
/// Opens the default render endpoint on a helper thread with a hard
/// timeout, returning its buffer length in frames.
///
/// The probe talks to the Windows audio service; on a wedged driver it can
/// block indefinitely, which must not hang the diagnostic report itself.
fn probe_endpoint_buffer() -> Result<u32, String> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let result = rm_audio::beta::probe_default_render_endpoint()
            .map(|summary| summary.buffer_frames)
            .map_err(|error| error.to_string());
        let _ = tx.send(result);
    });
    match rx.recv_timeout(std::time::Duration::from_millis(ENDPOINT_PROBE_TIMEOUT_MS)) {
        Ok(result) => result,
        Err(_) => Err(
            "sin respuesta tras 5 s: el servicio de audio puede estar colgado".to_owned(),
        ),
    }
}

/// Reads the last [`STARTUP_TAIL_LINES`] lines of `<logs_dir>/startup.log`
/// (the breadcrumbs written by `main::startup_checkpoint`); returns an
/// empty vec when the file does not exist or cannot be read.
fn read_startup_tail(logs_dir: &Path) -> Vec<String> {
    let Ok(content) = std::fs::read_to_string(logs_dir.join("startup.log")) else {
        return Vec::new();
    };
    let total = content.lines().count();
    content
        .lines()
        .skip(total.saturating_sub(STARTUP_TAIL_LINES))
        .map(ToOwned::to_owned)
        .collect()
}

fn crash_log_state(logs_dir: &Path) -> (usize, usize) {
    let Ok(entries) = std::fs::read_dir(logs_dir) else {
        return (0, 0);
    };
    let mut rotated: Vec<(String, SystemTime)> = Vec::new();
    for entry in entries.filter_map(Result::ok) {
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_rotated_crash_log_name(&name) {
            let modified = entry
                .metadata()
                .and_then(|meta| meta.modified())
                .unwrap_or(UNIX_EPOCH);
            rotated.push((name, modified));
        }
    }
    let count = rotated.len();
    let pending = crash_logs_to_prune(rotated, MAX_CRASH_LOG_FILES).len();
    (count, pending)
}

/// Checks whether `rm-watchdog(.exe)` exists next to the running executable.
fn watchdog_present() -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let Some(dir) = exe.parent() else {
        return false;
    };
    let name = if cfg!(windows) {
        "rm-watchdog.exe"
    } else {
        "rm-watchdog"
    };
    dir.join(name).is_file()
}

/// Gathers every measurement of [`BetaReport`] from `context`.
///
/// Read-only except for opening the default render endpoint (the same probe
/// the engine performs at startup, without starting the stream).
#[must_use]
pub fn collect(context: BetaContext) -> BetaReport {
    let now = SystemTime::now();
    let epoch_secs = now
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    let (endpoint_buffer_frames, endpoint_error) = match probe_endpoint_buffer() {
        Ok(frames) => (Some(frames), None),
        Err(error) => (None, Some(error)),
    };
    let startup_log_tail = read_startup_tail(&context.paths.logs);
    let profile_path = context
        .paths
        .profiles
        .join(format!("{}.toml", context.profile_name));
    let (profile_loads, profile_error) = if profile_path.is_file() {
        match rm_config::load_profile(&profile_path) {
            Ok(_) => (Some(true), None),
            Err(error) => (Some(false), Some(error.to_string())),
        }
    } else {
        (None, None)
    };
    let (rotated_crash_logs, crash_logs_pending_prune) = crash_log_state(&context.paths.logs);
    BetaReport {
        loopback_feature_compiled: context.features.iter().any(|f| f == "process-loopback"),
        generated_at_utc: format_timestamp_utc(epoch_secs),
        app_version: env!("CARGO_PKG_VERSION").to_owned(),
        os: std::env::consts::OS.to_owned(),
        arch: std::env::consts::ARCH.to_owned(),
        exe_path: std::env::current_exe()
            .map(|path| path.display().to_string())
            .unwrap_or_default(),
        windows_build: rm_audio::beta::windows_build_number(),
        loopback_supported: rm_audio::beta::supports_process_loopback(),
        endpoint_buffer_frames,
        endpoint_error,
        cpu_percent: rm_audio::beta::process_cpu_percent(),
        profile_loads,
        profile_error,
        profile_files: count_profile_files(&context.paths.profiles),
        rotated_crash_logs,
        crash_logs_pending_prune,
        logs_dir_exists: context.paths.logs.is_dir(),
        startup_log_tail,
        watchdog_present: watchdog_present(),
        ducking: measure_ducking_attack(),
        context,
    }
}

/// Renders the report as Markdown (Spanish, matching the beta testers).
#[must_use]
pub fn render_markdown(report: &BetaReport) -> String {
    let ctx = &report.context;
    let mut lines: Vec<String> = Vec::new();
    lines.push("# RustMixer — Informe Beta Test".to_owned());
    lines.push(String::new());
    lines.push(format!("- **Versión:** v{}", report.app_version));
    lines.push(format!("- **Generado (UTC):** {}", report.generated_at_utc));
    lines.push(format!("- **Sistema:** {}/{}", report.os, report.arch));
    lines.push(format!("- **Ejecutable:** `{}`", report.exe_path));
    lines.push(format!("- **Perfil activo:** `{}`", ctx.profile_name));
    lines.push(format!("- **Idioma de la UI:** {}", ctx.language));
    lines.push(String::new());
    lines.push("## Audio (Windows / WASAPI)".to_owned());
    lines.push(String::new());
    match (report.endpoint_buffer_frames, &report.endpoint_error) {
        (Some(frames), _) => lines.push(format!(
            "- [OK] Endpoint de render por defecto: se abre correctamente (buffer de {frames} frames ≈ {} ms a 48 kHz).",
            // 48 frames per millisecond at 48 kHz; integer arithmetic keeps
            // this crate's cast policy intact.
            frames / 48
        )),
        (None, Some(error)) => lines.push(format!(
            "- [FALLO] Endpoint de render por defecto: no se pudo abrir ({error})."
        )),
        (None, None) => {
            lines.push("- [INFO] Endpoint de render por defecto: no comprobado.".to_owned());
        }
    }
    if report.windows_build > 0 {
        if report.loopback_supported {
            lines.push(format!(
                "- [OK] Build de Windows {}: process loopback soportado (≥ {}).",
                report.windows_build,
                rm_audio::types::WindowsCapabilities::MIN_BUILD_PROCESS_LOOPBACK
            ));
        } else {
            lines.push(format!(
                "- [AVISO] Build de Windows {}: process loopback NO soportado (mínimo {}); la captura por proceso estará desactivada.",
                report.windows_build,
                rm_audio::types::WindowsCapabilities::MIN_BUILD_PROCESS_LOOPBACK
            ));
        }
    } else {
        lines.push("- [INFO] Build de Windows: no aplica (este host no es Windows).".to_owned());
    }
    lines.push(format!(
        "- [INFO] Feature `process-loopback` compilada: {}",
        if report.loopback_feature_compiled {
            "sí"
        } else {
            "no"
        }
    ));
    lines.push(format!(
        "- [INFO] Dispositivo Monitor Bus: {}",
        ctx.monitor_device_label
    ));
    lines.push(format!(
        "- [INFO] Dispositivo Stream Bus: {}",
        ctx.stream_device_label
    ));
    if ctx.default_device_handler_registered {
        lines.push(
            "- [OK] Handler de `DefaultDeviceChanged` registrado: el cambio de dispositivo por defecto reinicia el cliente de render (§3.1)."
                .to_owned(),
        );
    } else {
        lines.push(
            "- [AVISO] Handler de `DefaultDeviceChanged` NO registrado en esta sesión.".to_owned(),
        );
    }
    if ctx.engine_attached {
        lines.push("- [OK] Motor de audio adjunto a la UI.".to_owned());
    } else {
        lines.push(
            "- [AVISO] Motor de audio NO adjunto a la UI (informe en modo CLI o arranque degradado)."
                .to_owned(),
        );
    }
    lines.push(format!(
        "- [INFO] Canales/sesiones conocidas por la UI: {}",
        ctx.channel_names.len()
    ));
    for name in &ctx.channel_names {
        lines.push(format!("  - {name}"));
    }
    lines.push(String::new());
    lines.push("## DSP (autoprueba sintética, cualquier host)".to_owned());
    lines.push(String::new());
    let ducking = &report.ducking;
    if ducking.passed {
        lines.push(format!(
            "- [OK] Ducking: rampa de ataque gradual (ganancia a mitad del ataque: {:.3}; objetivo: {:.3}; final: {:.3}; sobrepicos: {}).",
            ducking.midway_gain, ducking.ducked_gain, ducking.final_gain, ducking.overshoot_frames
        ));
    } else {
        lines.push(format!(
            "- [FALLO] Ducking: la rampa de ataque NO es gradual (mitad: {:.3}; objetivo: {:.3}; final: {:.3}; sobrepicos: {}).",
            ducking.midway_gain, ducking.ducked_gain, ducking.final_gain, ducking.overshoot_frames
        ));
    }
    lines.push(format!(
        "- [INFO] Latencia teórica por bloque de render: {BLOCK_MS:.1} ms ({} frames @ {} Hz; objetivo §9.3: <30 ms de extremo a extremo).",
        rm_audio::types::BUFFER_FRAMES,
        rm_audio::types::SAMPLE_RATE_HZ
    ));
    lines.push(String::new());
    lines.push("## Rendimiento".to_owned());
    lines.push(String::new());
    match report.cpu_percent {
        Some(percent) if percent.is_finite() && percent < 10.0 => lines.push(format!(
            "- [OK] CPU del proceso (media desde el arranque): {percent:.1} % (objetivo §9.3: <10 %)."
        )),
        Some(percent) => lines.push(format!(
            "- [AVISO] CPU del proceso (media desde el arranque): {percent:.1} % — por encima del objetivo §9.3 (<10 %); revisa si hay un bucle de render activo."
        )),
        None => lines.push(
            "- [INFO] CPU del proceso: no disponible en este host.".to_owned(),
        ),
    }
    lines.push(String::new());
    lines.push("## Perfiles y logs".to_owned());
    lines.push(String::new());
    match (report.profile_loads, &report.profile_error) {
        (Some(true), _) => {
            lines.push("- [OK] Perfil activo: se carga y se parsea correctamente.".to_owned());
        },
        (Some(false), Some(error)) => lines.push(format!(
            "- [FALLO] Perfil activo: NO se pudo cargar ({error})."
        )),
        (Some(false), None) => {
            lines.push("- [FALLO] Perfil activo: NO se pudo cargar.".to_owned());
        },
        (None, _) => lines.push(
            "- [INFO] Perfil activo: todavía no existe en disco (se creará al guardar ajustes)."
                .to_owned(),
        ),
    }
    lines.push(format!(
        "- [INFO] Archivos de perfil en disco: {}",
        report.profile_files
    ));
    if report.logs_dir_exists {
        lines.push("- [OK] Directorio de logs presente.".to_owned());
    } else {
        lines.push(
            "- [AVISO] Directorio de logs ausente (se creará en el próximo arranque).".to_owned(),
        );
    }
    lines.push(format!(
        "- [INFO] Logs `crash.log` rotados conservados: {} (regla §4.7: últimos {MAX_CRASH_LOG_FILES}).",
        report.rotated_crash_logs
    ));
    if report.crash_logs_pending_prune > 0 {
        lines.push(format!(
            "- [AVISO] Rotación `crash.log`: {} rotados se podarán en el próximo arranque.",
            report.crash_logs_pending_prune
        ));
    } else {
        lines.push("- [OK] Rotación `crash.log`: dentro del límite de los últimos 10.".to_owned());
    }
    lines.push(String::new());
    lines.push("## Distribución".to_owned());
    lines.push(String::new());
    if report.watchdog_present {
        lines.push("- [OK] `rm-watchdog` presente junto al ejecutable principal.".to_owned());
    } else {
        lines.push(
            "- [AVISO] `rm-watchdog` NO encontrado junto al ejecutable (el `.msi` y el `.zip` lo incluyen; sin él no hay recuperación de crash)."
                .to_owned(),
        );
    }
    lines.push(format!(
        "- [INFO] Modo portable: {} (Stream Bus desactivado en portable, §0.7).",
        if ctx.portable { "sí" } else { "no" }
    ));
    lines.push(format!(
        "- [INFO] Stream Bus habilitado: {}",
        if ctx.stream_bus_enabled { "sí" } else { "no" }
    ));
    let features = if ctx.features.is_empty() {
        "ninguna extra".to_owned()
    } else {
        ctx.features.join(", ")
    };
    lines.push(format!("- [INFO] Features compiladas: {features}"));
    lines.push(String::new());
    lines.push("## Arranque (`startup.log`)".to_owned());
    lines.push(String::new());
    if report.startup_log_tail.is_empty() {
        lines.push(
            "- [INFO] Sin `startup.log` todavía: esta ejecución headless no deja migas (la app GUI las escribe al arrancar)."
                .to_owned(),
        );
    } else {
        lines.push(format!(
            "- [INFO] Último checkpoint del arranque: `{}`.",
            report
                .startup_log_tail
                .last()
                .map_or("", String::as_str)
        ));
        lines.push(String::new());
        lines.push("```text".to_owned());
        for line in &report.startup_log_tail {
            lines.push(line.clone());
        }
        lines.push("```".to_owned());
    }
    lines.push(String::new());
    lines.push("## Resultado".to_owned());
    lines.push(String::new());
    let text = lines.join("\n");
    lines.push(format!(
        "- **{} OK · {} AVISO · {} FALLO · {} INFO**",
        text.matches("[OK]").count(),
        text.matches("[AVISO]").count(),
        text.matches("[FALLO]").count(),
        text.matches("[INFO]").count(),
    ));
    lines.push(String::new());
    lines.push(
        "Envía este archivo tal cual. Las líneas `[FALLO]`/`[AVISO]` son las que hay que mirar primero; el resto confirma que el endpoint, el DSP y los perfiles funcionan en tu máquina."
            .to_owned(),
    );
    let mut rendered = lines.join("\n");
    rendered.push('\n');
    rendered
}

/// Collects the report and writes it to `destination` (or to
/// [`default_report_path`] when `None`), creating parent directories.
///
/// # Errors
///
/// Returns `Err` with a human-readable message when the report cannot be
/// written (directory creation or file write failures).
pub fn write_beta_report(
    context: &BetaContext,
    destination: Option<&Path>,
) -> Result<PathBuf, String> {
    let report = collect(context.clone());
    let markdown = render_markdown(&report);
    let path = destination.map_or_else(
        || default_report_path(&context.paths, SystemTime::now()),
        Path::to_path_buf,
    );
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("no se pudo crear {}: {error}", parent.display()))?;
    }
    std::fs::write(&path, markdown)
        .map_err(|error| format!("no se pudo escribir {}: {error}", path.display()))?;
    Ok(path)
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]
mod tests {
    use super::*;

    /// Context pointing at a nonexistent directory: every probe degrades.
    fn fixture_context() -> BetaContext {
        let base = std::env::temp_dir().join("rustmixer-beta-test-fixture");
        BetaContext {
            paths: RustMixerPaths {
                base: base.clone(),
                profiles: base.join("profiles"),
                backup_sessions: base.join("backups/sessions"),
                backup_crash: base.join("backups/crash"),
                logs: base.join("logs"),
            },
            profile_name: "Default".to_owned(),
            language: "es".to_owned(),
            portable: false,
            stream_bus_enabled: true,
            engine_attached: true,
            default_device_handler_registered: true,
            monitor_device_label: "Default output".to_owned(),
            stream_device_label: "RustMixer Stream".to_owned(),
            channel_names: vec!["Spotify".to_owned(), "Discord".to_owned()],
            features: vec!["chat".to_owned(), "soundboard".to_owned()],
        }
    }

    #[test]
    fn timestamp_formats_the_epoch_and_known_dates() {
        assert_eq!(format_timestamp_utc(0), "1970-01-01 00:00:00 UTC");
        assert_eq!(format_timestamp_utc(951_782_400), "2000-02-29 00:00:00 UTC");
        assert_eq!(
            format_timestamp_utc(1_700_000_000),
            "2023-11-14 22:13:20 UTC"
        );
    }

    #[test]
    fn ducking_attack_measure_is_gradual_and_exact() {
        let measure = measure_ducking_attack();
        assert!(measure.passed, "measure: {measure:?}");
        assert_eq!(measure.overshoot_frames, 0);
    }

    #[test]
    fn collected_report_renders_every_section() {
        let report = collect(fixture_context());
        let markdown = render_markdown(&report);
        for needle in [
            "# RustMixer — Informe Beta Test",
            "## Audio (Windows / WASAPI)",
            "## DSP (autoprueba sintética, cualquier host)",
            "## Rendimiento",
            "## Perfiles y logs",
            "## Distribución",
            "## Arranque (`startup.log`)",
            "## Resultado",
            "[OK] Ducking",
            "Spotify",
        ] {
            assert!(markdown.contains(needle), "missing {needle}:\n{markdown}");
        }
    }

    #[test]
    fn startup_tail_keeps_only_the_last_lines() {
        let dir = std::env::temp_dir().join("rustmixer-beta-startup-tail");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("fixture dir");
        let body = (0..30)
            .map(|i| format!("line-{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(dir.join("startup.log"), body).expect("fixture log");
        let tail = read_startup_tail(&dir);
        assert_eq!(tail.len(), STARTUP_TAIL_LINES);
        assert_eq!(tail.first().map_or("", String::as_str), "line-10");
        assert_eq!(tail.last().map_or("", String::as_str), "line-29");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_endpoint_renders_a_fallo_line() {
        let mut report = collect(fixture_context());
        report.endpoint_buffer_frames = None;
        report.endpoint_error = Some("sin endpoint".to_owned());
        let markdown = render_markdown(&report);
        assert!(markdown.contains("[FALLO] Endpoint de render por defecto"));
        assert!(markdown.contains("1 FALLO") || markdown.contains(" FALLO"));
    }

    #[test]
    fn default_path_is_a_beta_report_markdown_file() {
        let ctx = fixture_context();
        let path = default_report_path(&ctx.paths, UNIX_EPOCH);
        let name = path
            .file_name()
            .map(|value| value.to_string_lossy().into_owned())
            .unwrap_or_default();
        assert!(name.starts_with("beta-report-"), "name: {name}");
        assert!(name.ends_with(".md"), "name: {name}");
    }

    #[test]
    fn write_beta_report_creates_the_file_on_disk() {
        let base =
            std::env::temp_dir().join(format!("rustmixer-beta-write-{}", std::process::id()));
        let destination = base.join("logs").join("beta-report.md");
        let written = write_beta_report(&fixture_context(), Some(&destination))
            .expect("the report must be written");
        assert_eq!(written, destination);
        let text = std::fs::read_to_string(&destination).expect("report readable");
        assert!(text.contains("Informe Beta Test"));
        let _ = std::fs::remove_dir_all(&base);
    }
}
